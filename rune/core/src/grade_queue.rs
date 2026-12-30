//! The rules of the grade queue that need no Core: which errors are worth trying again, how long
//! each retry waits, how many other failures a grade gets, and the id a write is given. The lanes
//! that apply them are in Core ([`Core::queue_grade`](crate::Core)).

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How many times a grade may fail for a reason that is not transient before it is dropped: the
/// fifth failure drops it.
pub const MAX_OTHER_FAILURES: u32 = 5;

/// What an error's message says when the failure is of the kind that goes away by itself: the
/// worker timed out or ended, a network call failed, a pipe broke. A message that holds one of
/// these, in any letter case, is transient; any other is not. (`ErrorKind` is not used for this:
/// the bridge gives the kind of a worker's failure from its text only.) "The library is busy" is
/// not among them, so a grade that meets a library locked by a long job counts that as a failure
/// that is not transient.
pub const TRANSIENT_WORDS: [&str; 14] = [
    "timed out",
    "worker server",
    "failed to launch",
    "worker exited",
    "pool shut down",
    "network",
    "econnrefused",
    "econnreset",
    "enotfound",
    "connection refused",
    "connection reset",
    "broken pipe",
    "i/o error",
    "io error",
];

/// Whether a failure with this message is retried with no limit.
pub fn is_transient(message: &str) -> bool {
    let message = message.to_lowercase();
    TRANSIENT_WORDS.iter().any(|word| message.contains(word))
}

/// How long to wait before the next try of a write that has failed `failures` times (at least 1):
/// the first of `delays` after the first failure, the second after the second, and the third
/// after that, for as long as it fails.
pub fn retry_delay(delays: &[Duration; 3], failures: u32) -> Duration {
    let at = (failures.max(1) - 1).min(2) as usize;
    delays[at]
}

/// The text a dropped grade is announced with.
pub fn dropped_message(why: &str) -> String {
    format!("A grade couldn't be saved: {why}")
}

/// The keys a study write's digest has, as the worker (`digest_key`) and v0.6.3's screens
/// (`lectureKey`) read it: backslashes are separators; from a `digests/` on is the key, the first
/// one for the worker and the last one for the screens (they differ in a class named `digests`,
/// where `digests/digests/a.md` is the worker's own key and `digests/a.md` the screens'); a name
/// with no folder is in `digests/`; anything else is its own key. A write is of a lecture when it
/// has a key in common with the lecture's digest.
pub fn lecture_keys(digest: &str) -> Vec<String> {
    let normalized = digest.replace('\\', "/");
    let bare = !digest.contains(['/', '\\']) && digest != "." && digest != "..";
    let mut keys = Vec::new();
    let mut add = |key: String| {
        if !keys.contains(&key) {
            keys.push(key);
        }
    };
    match (normalized.find("digests/"), normalized.rfind("digests/")) {
        (Some(first), Some(last)) => {
            add(normalized[first..].to_string());
            add(normalized[last..].to_string());
        }
        _ if bare => add(format!("digests/{digest}")),
        _ => {
            add(digest.to_string());
            add(normalized);
        }
    }
    keys
}

/// Whether two digests, in whatever spelling, name one lecture.
pub fn same_lecture(a: &str, b: &str) -> bool {
    let keys = lecture_keys(b);
    lecture_keys(a).iter().any(|key| keys.contains(key))
}

/// The SHA-256 of `bytes` as lower-case hex: what a hold keeps of the digest it was opened for.
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A new random id in the form of a version 4 UUID, which the worker keeps to tell a write it has
/// seen already. The bits come from the system's random keys for hashing, mixed with the time and a
/// counter, so two ids of one run never meet.
pub fn new_write_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut bytes = [0u8; 16];
    for half in bytes.chunks_mut(8) {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
        hasher.write_u128(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| since.as_nanos()),
        );
        hasher.write_u32(std::process::id());
        half.copy_from_slice(&hasher.finish().to_le_bytes());
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}
