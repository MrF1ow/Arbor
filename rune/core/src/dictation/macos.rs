//! The real platform: the speech recogniser, the microphone permission and the audio engine of
//! macOS, as v0.6.3 used them, ported to this crate's session.
//!
//! This is the only file that names what asks or listens (`SFSpeechRecognizer`,
//! `AVCaptureDevice`, `AVAudioEngine`). Each method that does takes the [`Cleared`] the session
//! got from [`clear`](super::clear) and does not trust it, since a `Cleared` is not tied to the
//! platform that made it. Each starts by looking at this platform's own [`Platform::declared`]
//! (the main bundle's `Info.plist`, which asks nobody) through `decide`, and refuses
//! (`Permission::Denied`, or `ListenError::Failed` with the denied code and text) before it names
//! anything of the system. So whoever calls them, a program that is not an app bundle with both
//! usage descriptions is never asked about speech or the microphone, and never has them switched
//! on. No test calls them: `tests/dictation_bypass.rs` reads this source and checks that each
//! function that names the system's asking or listening takes a `Cleared` and starts with that
//! look.
//!
//! The recogniser calls back on a queue of its own, never the UI thread's, so a result is
//! delivered whether or not the UI thread's loop is turning. The tap runs on the audio thread
//! and only counts and appends; a panic in any callback is caught and ends the session.

use std::cell::RefCell;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::Bool;
use objc2::{AnyThread, ClassType, MainThreadMarker};
use objc2_av_foundation::{AVAuthorizationStatus, AVCaptureDevice, AVMediaTypeAudio};
use objc2_avf_audio::{AVAudioEngine, AVAudioFormat, AVAudioNode, AVAudioPCMBuffer, AVAudioTime};
use objc2_foundation::{NSBundle, NSError, NSOperationQueue, NSString};
use objc2_speech::{
    SFSpeechAudioBufferRecognitionRequest, SFSpeechRecognitionResult, SFSpeechRecognitionTask,
    SFSpeechRecognizer, SFSpeechRecognizerAuthorizationStatus,
};

use super::platform::{
    decide, Cleared, Declared, Ears, ListenError, Listening, OnMain, Permission, Platform,
};
use super::text::{channel_is_audible, failed_message, unavailable_message};

/// What dictation asks of macOS.
pub(super) struct System;

/// Whether the main bundle's `Info.plist` has a non-empty text under `key`.
fn describes(key: &str) -> bool {
    let key = NSString::from_str(key);
    NSBundle::mainBundle()
        .objectForInfoDictionaryKey(&key)
        .and_then(|value| value.downcast::<NSString>().ok())
        .is_some_and(|text| !text.to_string().trim().is_empty())
}

/// Calls `answer` the first time the returned closure is called; a system callback may be made
/// more than once, and a panic in `answer` must not cross back into the system.
fn answering(answer: Box<dyn FnOnce(Permission) + Send>) -> impl Fn(Permission) + 'static {
    let slot = Mutex::new(Some(answer));
    move |permission| {
        let answer = slot.lock().ok().and_then(|mut slot| slot.take());
        if let Some(answer) = answer {
            let _ = catch_unwind(AssertUnwindSafe(|| answer(permission)));
        }
    }
}

impl Platform for System {
    fn declared(&self) -> Declared {
        Declared {
            speech: describes("NSSpeechRecognitionUsageDescription"),
            microphone: describes("NSMicrophoneUsageDescription"),
        }
    }

    fn speech_permission(
        &self,
        _ok: &Cleared,
        _on: &OnMain,
        answer: Box<dyn FnOnce(Permission) + Send>,
    ) {
        if decide(self.declared()).is_err() {
            answer(Permission::Denied);
            return;
        }
        let status = unsafe { SFSpeechRecognizer::authorizationStatus() };
        match status {
            SFSpeechRecognizerAuthorizationStatus::Authorized => answer(Permission::Granted),
            SFSpeechRecognizerAuthorizationStatus::NotDetermined => {
                let give = answering(answer);
                let block = RcBlock::new(move |auth: SFSpeechRecognizerAuthorizationStatus| {
                    give(
                        if auth == SFSpeechRecognizerAuthorizationStatus::Authorized {
                            Permission::Granted
                        } else {
                            Permission::Denied
                        },
                    );
                });
                unsafe { SFSpeechRecognizer::requestAuthorization(&block) };
            }
            _ => answer(Permission::Denied),
        }
    }

    fn microphone_permission(
        &self,
        _ok: &Cleared,
        _on: &OnMain,
        answer: Box<dyn FnOnce(Permission) + Send>,
    ) {
        if decide(self.declared()).is_err() {
            answer(Permission::Denied);
            return;
        }
        let Some(media_type) = (unsafe { AVMediaTypeAudio }) else {
            answer(Permission::Unusable);
            return;
        };
        let status = unsafe { AVCaptureDevice::authorizationStatusForMediaType(media_type) };
        match status {
            AVAuthorizationStatus::Authorized => answer(Permission::Granted),
            AVAuthorizationStatus::NotDetermined => {
                let give = answering(answer);
                let block = RcBlock::new(move |granted: Bool| {
                    give(if granted.as_bool() {
                        Permission::Granted
                    } else {
                        Permission::Denied
                    });
                });
                unsafe {
                    AVCaptureDevice::requestAccessForMediaType_completionHandler(
                        media_type, &block,
                    );
                }
            }
            _ => answer(Permission::Denied),
        }
    }

    fn listen(
        &self,
        _ok: &Cleared,
        _on: &OnMain,
        ears: Arc<dyn Ears>,
        wanted: &dyn Fn() -> bool,
    ) -> Result<Box<dyn Listening>, ListenError> {
        if let Err(denied) = decide(self.declared()) {
            return Err(ListenError::Failed {
                code: denied.code(),
                message: denied.message(),
            });
        }
        let failed = |code: &'static str, message: String| ListenError::Failed { code, message };
        if MainThreadMarker::new().is_none() {
            return Err(failed("failed", failed_message(None)));
        }
        let alloc = SFSpeechRecognizer::alloc();
        let Some(recognizer) = (unsafe { SFSpeechRecognizer::init(alloc) }) else {
            return Err(failed("unavailable", unavailable_message()));
        };
        if !unsafe { recognizer.isAvailable() } {
            return Err(failed("unavailable", unavailable_message()));
        }
        // Results come on a queue of their own: they arrive whether or not the UI thread's
        // loop is turning.
        let queue = NSOperationQueue::new();
        queue.setMaxConcurrentOperationCount(1);
        unsafe { recognizer.setQueue(&queue) };

        if !wanted() {
            return Err(ListenError::Aborted);
        }

        let request = unsafe { SFSpeechAudioBufferRecognitionRequest::new() };
        let request_super = request.as_super();
        unsafe {
            request_super.setShouldReportPartialResults(true);
            // Punctuation stays off. On macOS it combines with on-device recognition
            // and the transcript comes back empty.
        }

        let engine = unsafe { AVAudioEngine::new() };
        let input = unsafe { engine.inputNode() };
        let node = input.as_super().as_super();
        // A tap on an unconnected input node records silence on macOS. Connect it
        // to the mixer, muted, so the hardware format is real and nothing plays back.
        let format = match microphone_format(node) {
            Ok(format) => format,
            Err(message) => return Err(failed("failed", message)),
        };
        let mixer = unsafe { engine.mainMixerNode() };
        unsafe {
            engine.connect_to_format(node, mixer.as_super(), Some(&format));
            mixer.setOutputVolume(0.0);
        }

        let request_for_tap = request.clone();
        let ears_for_tap = ears.clone();
        let tap_block = RcBlock::new(
            move |buffer: NonNull<AVAudioPCMBuffer>, _when: NonNull<AVAudioTime>| {
                // On the audio thread: count and append, take no lock, log nothing.
                let _ = catch_unwind(AssertUnwindSafe(|| {
                    let pcm = unsafe { buffer.as_ref() };
                    ears_for_tap.audio(buffer_is_audible(pcm));
                    unsafe { request_for_tap.appendAudioPCMBuffer(pcm) };
                }));
            },
        );
        unsafe {
            node.installTapOnBus_bufferSize_format_block(
                0,
                4096,
                Some(&format),
                RcBlock::as_ptr(&tap_block),
            );
        }

        unsafe { engine.prepare() };
        // The last look before the microphone is switched on.
        if !wanted() {
            unsafe { node.removeTapOnBus(0) };
            return Err(ListenError::Aborted);
        }
        if let Err(err) = unsafe { engine.startAndReturnError() } {
            unsafe { node.removeTapOnBus(0) };
            let detail = err.localizedDescription().to_string();
            return Err(failed("failed", failed_message(Some(&detail))));
        }
        if !wanted() {
            unsafe { node.removeTapOnBus(0) };
            unsafe { engine.stop() };
            return Err(ListenError::Aborted);
        }

        let result_handler = RcBlock::new(
            move |result: *mut SFSpeechRecognitionResult, error: *mut NSError| {
                let outcome = catch_unwind(AssertUnwindSafe(|| {
                    if let Some(result) = unsafe { result.as_ref() } {
                        let text =
                            unsafe { result.bestTranscription().formattedString().to_string() };
                        let is_final = unsafe { result.isFinal() };
                        ears.result(&text, is_final);
                    } else if let Some(error) = unsafe { error.as_ref() } {
                        let detail = error.localizedDescription().to_string();
                        ears.task_error(error.code() as i64, &detail);
                    }
                }));
                if outcome.is_err() {
                    ears.crashed();
                }
            },
        );
        let task = unsafe {
            recognizer.recognitionTaskWithRequest_resultHandler(request_super, &result_handler)
        };

        Ok(Box::new(Live {
            objects: RefCell::new(Some(Objects {
                _recognizer: recognizer,
                _queue: queue,
                engine,
                request,
                task,
                _tap_block: tap_block,
                _result_handler: result_handler,
            })),
        }))
    }
}

fn format_is_usable(format: &AVAudioFormat) -> bool {
    unsafe { format.sampleRate() > 0.0 && format.channelCount() > 0 }
}

/// The hardware input format. The input node cannot convert, so the tap and the
/// mixer connection both have to use it. The output format is often 0 Hz until
/// that connection exists.
fn microphone_format(node: &AVAudioNode) -> Result<Retained<AVAudioFormat>, String> {
    let input = unsafe { node.inputFormatForBus(0) };
    if format_is_usable(&input) {
        return Ok(input);
    }
    let output = unsafe { node.outputFormatForBus(0) };
    if format_is_usable(&output) {
        return Ok(output);
    }
    Err("The microphone isn't ready. Check the input device in System Settings › Sound.".into())
}

fn buffer_is_audible(buffer: &AVAudioPCMBuffer) -> bool {
    let frames = unsafe { buffer.frameLength() } as usize;
    if frames == 0 {
        return false;
    }
    let channels = unsafe { buffer.floatChannelData() };
    if channels.is_null() {
        // Not float PCM. A delivered buffer still counts as audio.
        return true;
    }
    let samples = unsafe { std::slice::from_raw_parts((*channels).as_ptr(), frames) };
    channel_is_audible(samples)
}

/// The system objects of one listening session.
struct Objects {
    // The task stops delivering results if its recogniser is released, so keep it alive.
    _recognizer: Retained<SFSpeechRecognizer>,
    _queue: Retained<NSOperationQueue>,
    engine: Retained<AVAudioEngine>,
    request: Retained<SFSpeechAudioBufferRecognitionRequest>,
    task: Retained<SFSpeechRecognitionTask>,
    _tap_block: RcBlock<dyn Fn(NonNull<AVAudioPCMBuffer>, NonNull<AVAudioTime>)>,
    _result_handler: RcBlock<dyn Fn(*mut SFSpeechRecognitionResult, *mut NSError)>,
}

impl Objects {
    fn take_microphone_off(&self) {
        let input = unsafe { self.engine.inputNode() };
        let node = input.as_super().as_super();
        unsafe { node.removeTapOnBus(0) };
        unsafe { self.engine.stop() };
    }

    fn let_go(&self) {
        self.take_microphone_off();
        unsafe { self.task.cancel() };
    }
}

/// A listening session. Its objects belong to the UI thread: each method looks at the thread
/// itself before it touches them, so a call from anywhere else does nothing.
struct Live {
    objects: RefCell<Option<Objects>>,
}

// SAFETY: `objects` is reached only on the UI thread. `end_audio` and `let_go` take a
// `MainThreadMarker` before they borrow it, and only the UI thread can get one; `Drop` tears the
// objects down on that thread and leaves them alone on any other. So no object, and not the
// `RefCell` that holds them, is ever used from two threads, whatever thread the owner of the
// listener is on or calls it from.
unsafe impl Send for Live {}
unsafe impl Sync for Live {}

impl Listening for Live {
    fn end_audio(&self, _on: &OnMain) {
        let Some(_main) = MainThreadMarker::new() else {
            return;
        };
        if let Some(objects) = self.objects.borrow().as_ref() {
            objects.take_microphone_off();
            // endAudio tells the request no more samples are coming. finish asks
            // the task to produce the final transcript from what it already has.
            unsafe { objects.request.endAudio() };
            unsafe { objects.task.finish() };
        }
    }

    fn let_go(&self, _on: &OnMain) {
        let Some(_main) = MainThreadMarker::new() else {
            return;
        };
        let objects = self.objects.borrow_mut().take();
        if let Some(objects) = objects {
            objects.let_go();
        }
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        if let Some(objects) = self.objects.get_mut().take() {
            if MainThreadMarker::new().is_some() {
                objects.let_go();
            } else {
                // Dropped away from the UI thread (its step was never run): the system's objects
                // are left as they are rather than torn down on the wrong thread.
                std::mem::forget(objects);
            }
        }
    }
}
