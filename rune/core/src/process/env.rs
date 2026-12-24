//! The variables no child process gets.

/// What a coding-agent terminal sets. The Python worker refuses to run the Claude provider when
/// it sees them (it assumes a nested session), and a worker's own `claude` call must not write
/// into the session that launched Arbor, reach its socket or take on its settings (such as its
/// reasoning effort). So no child gets them, whatever shell the app was started from.
pub const AGENT_ENV_VARS: [&str; 14] = [
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_SSE_PORT",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_CHILD_NOTES_DIR",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_EFFORT",
    "CLAUDE_PID",
    "CLAUDE_AGENT_SDK_VERSION",
    "AI_AGENT",
];

/// The three variables the Python worker is given for the providers that go over HTTP.
pub const WORKER_KEY_VARS: [&str; 3] = [
    "ARBOR_OPENAI_API_KEY",
    "ARBOR_ANTHROPIC_API_KEY",
    "ARBOR_ALLOW_REMOTE_API",
];

/// The variables a key could arrive in from the shell the app was started in: Arbor's own three,
/// the two the providers' own tools read, and the two the Python worker reads for the providers
/// whose keys it takes from the environment: `XAI_API_KEY`, Grok's API key, and
/// `ARBOR_LMSTUDIO_API_KEY`, LM Studio's. A child gets none of them from the inherited environment; the Python worker's
/// call puts its three back from a [`crate::WorkerEnv`] and nothing else does.
///
/// Left alone on purpose: `ANTHROPIC_AUTH_TOKEN`, `CLAUDE_CODE_OAUTH_TOKEN` and `GROK_AUTH`.
/// They are how a user signs the provider's own tool in (`claude`, `grok`), not a key Arbor
/// sends anywhere, and v0.6.3 passes them, so a CLI that was set up with one keeps working.
pub const KEY_ENV_VARS: [&str; 7] = [
    "ARBOR_OPENAI_API_KEY",
    "ARBOR_ANTHROPIC_API_KEY",
    "ARBOR_ALLOW_REMOTE_API",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "XAI_API_KEY",
    "ARBOR_LMSTUDIO_API_KEY",
];

/// Whether `name` is one a caller may not set on a child by name.
pub fn is_withheld(name: &str) -> bool {
    AGENT_ENV_VARS.contains(&name) || KEY_ENV_VARS.contains(&name)
}
