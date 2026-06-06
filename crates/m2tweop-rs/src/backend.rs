use std::fmt;

/// Platform/native boundary for behavior that needs the actual game process.
///
/// This is intentionally narrow for the first backend slice: upstream
/// `gameHelpers::scriptCommandLua` forwards Lua-visible `M2TWEOP.scriptCommand`
/// to the native script command hook, and `setScriptCounter` falls back to
/// `scriptCommand("set_event_counter", "<name> <value>")` when a counter does
/// not already exist. Broader campaign, battle, renderer, and memory hooks
/// should be added here only after the upstream source contract is locked.
///
/// Source: M2TWEOP-library commit 0899bf7,
/// `M2TWEOP Code/M2TWEOP library/types/gameHelpers.cpp:248-257,299-306`.
pub trait GameBackend {
    fn script_command(&mut self, command: &str, args: &str) -> Result<(), GameBackendError>;

    fn call_console(&mut self, _command: &str, _args: &str) -> Result<String, GameBackendError> {
        Err(GameBackendError::NativeHookRequired)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GameBackendError {
    NativeHookRequired,
    Message(String),
}

impl fmt::Display for GameBackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GameBackendError::NativeHookRequired => write!(f, "native game hook required"),
            GameBackendError::Message(message) => write!(f, "{message}"),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct NoopGameBackend;

impl GameBackend for NoopGameBackend {
    fn script_command(&mut self, _command: &str, _args: &str) -> Result<(), GameBackendError> {
        Err(GameBackendError::NativeHookRequired)
    }
}
