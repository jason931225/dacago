#![forbid(unsafe_code)]

pub mod backend;
pub mod platform;

use backend::{GameBackend, GameBackendError, NoopGameBackend};
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

/// Minimal Lua-compatible value carrier for contract tests before binding to LuaJIT/Lua 5.1.
#[derive(Debug, Clone, PartialEq)]
pub enum LuaValue {
    Nil,
    Bool(bool),
    Integer(i64),
    Number(f64),
    String(String),
}

impl LuaValue {
    fn type_name(&self) -> &'static str {
        match self {
            LuaValue::Nil => "nil",
            LuaValue::Bool(_) => "bool",
            LuaValue::Integer(_) => "int",
            LuaValue::Number(_) => "number",
            LuaValue::String(_) => "string",
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            LuaValue::String(value) => Some(value),
            _ => None,
        }
    }

    fn as_i64(&self) -> Option<i64> {
        match self {
            LuaValue::Integer(value) => Some(*value),
            _ => None,
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            LuaValue::Integer(value) => Some(*value as f64),
            LuaValue::Number(value) => Some(*value),
            _ => None,
        }
    }
}

impl From<&str> for LuaValue {
    fn from(value: &str) -> Self {
        LuaValue::String(value.to_owned())
    }
}

impl From<String> for LuaValue {
    fn from(value: String) -> Self {
        LuaValue::String(value)
    }
}

impl From<i64> for LuaValue {
    fn from(value: i64) -> Self {
        LuaValue::Integer(value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EopError {
    UnknownFunction {
        lua_path: String,
    },
    ArityMismatch {
        lua_path: String,
        expected: usize,
        actual: usize,
    },
    TypeMismatch {
        lua_path: String,
        index: usize,
        expected: &'static str,
        actual: &'static str,
    },
    NativeHookRequired {
        lua_path: String,
    },
    NativeHookFailed {
        lua_path: String,
        message: String,
    },
    Io {
        lua_path: String,
        message: String,
    },
}

impl fmt::Display for EopError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EopError::UnknownFunction { lua_path } => {
                write!(f, "unknown EOP Lua function: {lua_path}")
            }
            EopError::ArityMismatch {
                lua_path,
                expected,
                actual,
            } => write!(f, "{lua_path} expected {expected} args, got {actual}"),
            EopError::TypeMismatch {
                lua_path,
                index,
                expected,
                actual,
            } => write!(
                f,
                "{lua_path} arg {index} expected {expected}, got {actual}"
            ),
            EopError::NativeHookRequired { lua_path } => {
                write!(f, "{lua_path} requires native game hooks")
            }
            EopError::NativeHookFailed { lua_path, message } => {
                write!(f, "{lua_path} native hook failed: {message}")
            }
            EopError::Io { lua_path, message } => write!(f, "{lua_path} I/O error: {message}"),
        }
    }
}

impl Error for EopError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImplementationStatus {
    /// Implemented as source-faithful pure/state behavior, without process memory access.
    ImplementedPureState,
    /// Implemented against an explicit Rust model of game data that must be seeded by a backend.
    ImplementedModelState,
    /// Implemented as source-faithful host I/O. Callers must provide trusted paths/scripts.
    ImplementedHostIo,
    /// Contract is known, but behavior requires game memory, renderer, campaign, or battle hooks.
    NativeHookRequired,
    /// Contract has been discovered but not implemented yet.
    PendingContract,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamContract {
    pub name: &'static str,
    pub lua_type: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReturnContract {
    pub lua_type: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionContract {
    pub lua_path: &'static str,
    pub params: &'static [ParamContract],
    pub returns: &'static [ReturnContract],
    pub status: ImplementationStatus,
    pub upstream_source: &'static str,
}

const STRING_KEY_VALUE_PARAMS: &[ParamContract] = &[
    ParamContract {
        name: "key",
        lua_type: "string",
    },
    ParamContract {
        name: "value",
        lua_type: "string",
    },
];
const STRING_KEY_PARAMS: &[ParamContract] = &[ParamContract {
    name: "key",
    lua_type: "string",
}];
const COUNTER_SET_PARAMS: &[ParamContract] = &[
    ParamContract {
        name: "counterName",
        lua_type: "string",
    },
    ParamContract {
        name: "value",
        lua_type: "int",
    },
];
const COUNTER_GET_PARAMS: &[ParamContract] = &[ParamContract {
    name: "counterName",
    lua_type: "string",
}];
const COMMAND_OPTIONAL_ARGS_PARAMS: &[ParamContract] = &[
    ParamContract {
        name: "command",
        lua_type: "string",
    },
    ParamContract {
        name: "args",
        lua_type: "string",
    },
];
const ONE_STRING_PARAM: &[ParamContract] = &[ParamContract {
    name: "value",
    lua_type: "string",
}];
const COPY_FILE_PARAMS: &[ParamContract] = &[
    ParamContract {
        name: "file",
        lua_type: "string",
    },
    ParamContract {
        name: "to",
        lua_type: "string",
    },
];
const ADD_BANNER_PARAMS: &[ParamContract] = &[
    ParamContract {
        name: "name",
        lua_type: "string",
    },
    ParamContract {
        name: "filePath",
        lua_type: "string",
    },
    ParamContract {
        name: "topLeftX",
        lua_type: "float",
    },
    ParamContract {
        name: "topLeftY",
        lua_type: "float",
    },
    ParamContract {
        name: "bottomRightX",
        lua_type: "float",
    },
    ParamContract {
        name: "bottomRightY",
        lua_type: "float",
    },
];
const STRING_RETURN: &[ReturnContract] = &[ReturnContract { lua_type: "string" }];
const INT_RETURN: &[ReturnContract] = &[ReturnContract { lua_type: "int" }];
const NO_RETURNS: &[ReturnContract] = &[];

/// Initial source-faithful AGO-required contract slice.
///
/// Source references are local paths inside https://github.com/EOP-Labs/M2TWEOP-library at commit 0899bf7.
pub fn contract_registry() -> &'static [FunctionContract] {
    &[
        FunctionContract {
            lua_path: "M2TWEOP.getModPath",
            params: &[],
            returns: STRING_RETURN,
            status: ImplementationStatus::ImplementedPureState,
            upstream_source:
                "M2TWEOP Code/M2TWEOP library/luaPlugin.cpp:327; types/gameHelpers.cpp:706",
        },
        FunctionContract {
            lua_path: "M2TWEOP.getModFolderName",
            params: &[],
            returns: STRING_RETURN,
            status: ImplementationStatus::ImplementedPureState,
            upstream_source:
                "M2TWEOP Code/M2TWEOP library/luaPlugin.cpp:337; types/gameHelpers.cpp:729",
        },
        FunctionContract {
            lua_path: "M2TWEOP.getPluginPath",
            params: &[],
            returns: STRING_RETURN,
            status: ImplementationStatus::ImplementedPureState,
            upstream_source:
                "M2TWEOP Code/M2TWEOP library/luaPlugin.cpp:529; types/gameHelpers.cpp:710",
        },
        FunctionContract {
            lua_path: "M2TWEOP.getGameVersion",
            params: &[],
            returns: INT_RETURN,
            status: ImplementationStatus::ImplementedPureState,
            upstream_source: "M2TWEOP Code/M2TWEOP library/luaPlugin.cpp:501",
        },
        FunctionContract {
            lua_path: "M2TWEOP.logGame",
            params: ONE_STRING_PARAM,
            returns: NO_RETURNS,
            status: ImplementationStatus::ImplementedPureState,
            upstream_source: "M2TWEOP Code/M2TWEOP library/luaPlugin.cpp:538",
        },
        FunctionContract {
            lua_path: "M2TWEOP.getReligion",
            params: ONE_STRING_PARAM,
            returns: INT_RETURN,
            status: ImplementationStatus::ImplementedModelState,
            upstream_source:
                "M2TWEOP Code/M2TWEOP library/luaPlugin.cpp:869; types/gameHelpers.cpp:416",
        },
        FunctionContract {
            lua_path: "M2TWEOP.getCultureID",
            params: ONE_STRING_PARAM,
            returns: INT_RETURN,
            status: ImplementationStatus::ImplementedModelState,
            upstream_source:
                "M2TWEOP Code/M2TWEOP library/luaPlugin.cpp:879; types/gameHelpers.cpp:441",
        },
        FunctionContract {
            lua_path: "M2TWEOP.copyFile",
            params: COPY_FILE_PARAMS,
            returns: NO_RETURNS,
            status: ImplementationStatus::ImplementedHostIo,
            upstream_source:
                "M2TWEOP Code/M2TWEOP library/luaPlugin.cpp:452; types/gameHelpers.cpp:744",
        },
        FunctionContract {
            lua_path: "M2TWEOP.setExpandedString",
            params: STRING_KEY_VALUE_PARAMS,
            returns: NO_RETURNS,
            status: ImplementationStatus::ImplementedModelState,
            upstream_source:
                "M2TWEOP Code/M2TWEOP library/luaPlugin.cpp:462; types/gameHelpers.cpp:767",
        },
        FunctionContract {
            lua_path: "M2TWEOP.getExpandedString",
            params: STRING_KEY_PARAMS,
            returns: STRING_RETURN,
            status: ImplementationStatus::ImplementedModelState,
            upstream_source:
                "M2TWEOP Code/M2TWEOP library/luaPlugin.cpp:472; types/gameHelpers.cpp:780",
        },
        FunctionContract {
            lua_path: "M2TWEOP.setStratString",
            params: STRING_KEY_VALUE_PARAMS,
            returns: NO_RETURNS,
            status: ImplementationStatus::ImplementedModelState,
            upstream_source:
                "M2TWEOP Code/M2TWEOP library/luaPlugin.cpp:482; types/gameHelpers.cpp:3415",
        },
        FunctionContract {
            lua_path: "M2TWEOP.getStratString",
            params: STRING_KEY_PARAMS,
            returns: STRING_RETURN,
            status: ImplementationStatus::ImplementedModelState,
            upstream_source:
                "M2TWEOP Code/M2TWEOP library/luaPlugin.cpp:492; types/gameHelpers.cpp:3434",
        },
        FunctionContract {
            lua_path: "M2TWEOP.setScriptCounter",
            params: COUNTER_SET_PARAMS,
            returns: NO_RETURNS,
            status: ImplementationStatus::ImplementedModelState,
            upstream_source:
                "M2TWEOP Code/M2TWEOP library/luaPlugin.cpp:1024; types/gameHelpers.cpp:248",
        },
        FunctionContract {
            lua_path: "M2TWEOP.getScriptCounter",
            params: COUNTER_GET_PARAMS,
            returns: INT_RETURN,
            status: ImplementationStatus::ImplementedModelState,
            upstream_source:
                "M2TWEOP Code/M2TWEOP library/luaPlugin.cpp:1040; types/gameHelpers.cpp:275",
        },
        FunctionContract {
            lua_path: "M2TWEOP.addBanner",
            params: ADD_BANNER_PARAMS,
            returns: NO_RETURNS,
            status: ImplementationStatus::ImplementedModelState,
            upstream_source: "M2TWEOP Code/M2TWEOP library/luaPlugin.cpp:1313; types/army.cpp:134",
        },
        FunctionContract {
            lua_path: "M2TWEOP.callConsole",
            params: COMMAND_OPTIONAL_ARGS_PARAMS,
            returns: STRING_RETURN,
            status: ImplementationStatus::NativeHookRequired,
            upstream_source:
                "M2TWEOP Code/M2TWEOP library/luaPlugin.cpp:1014; types/gameHelpers.cpp:192",
        },
        FunctionContract {
            lua_path: "M2TWEOP.scriptCommand",
            params: COMMAND_OPTIONAL_ARGS_PARAMS,
            returns: NO_RETURNS,
            status: ImplementationStatus::NativeHookRequired,
            upstream_source: "M2TWEOP Code/M2TWEOP library/luaPlugin.cpp:1335",
        },
        FunctionContract {
            lua_path: "M2TWEOP.getRebelFaction",
            params: &[ParamContract {
                name: "name",
                lua_type: "string",
            }],
            returns: &[ReturnContract {
                lua_type: "eopRebelFaction",
            }],
            status: ImplementationStatus::NativeHookRequired,
            upstream_source: "M2TWEOP Code/M2TWEOP library/luaPlugin.cpp:1059",
        },
    ]
}

pub fn contract_for(lua_path: &str) -> Option<&'static FunctionContract> {
    contract_registry()
        .iter()
        .find(|contract| contract.lua_path == lua_path)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContractSummary {
    pub total: usize,
    pub implemented_pure_state: usize,
    pub implemented_model_state: usize,
    pub implemented_host_io: usize,
    pub native_hook_required: usize,
    pub pending_contract: usize,
}

impl ContractSummary {
    pub fn implemented_count(self) -> usize {
        self.implemented_pure_state + self.implemented_model_state + self.implemented_host_io
    }
}

pub fn contract_summary() -> ContractSummary {
    let mut summary = ContractSummary {
        total: 0,
        implemented_pure_state: 0,
        implemented_model_state: 0,
        implemented_host_io: 0,
        native_hook_required: 0,
        pending_contract: 0,
    };

    for contract in contract_registry() {
        summary.total += 1;
        match contract.status {
            ImplementationStatus::ImplementedPureState => summary.implemented_pure_state += 1,
            ImplementationStatus::ImplementedModelState => summary.implemented_model_state += 1,
            ImplementationStatus::ImplementedHostIo => summary.implemented_host_io += 1,
            ImplementationStatus::NativeHookRequired => summary.native_hook_required += 1,
            ImplementationStatus::PendingContract => summary.pending_contract += 1,
        }
    }

    summary
}

#[derive(Debug, Clone, PartialEq)]
pub struct BannerSymbol {
    pub file_path: String,
    pub texture_index: i64,
    pub top_left_x: f64,
    pub top_left_y: f64,
    pub bottom_right_x: f64,
    pub bottom_right_y: f64,
}

#[derive(Debug, Clone)]
pub struct EopRuntime<B = NoopGameBackend> {
    mod_path: PathBuf,
    plugin_path: PathBuf,
    game_version: i64,
    backend: B,
    log: Vec<String>,
    religion_index: BTreeMap<String, i64>,
    culture_index: BTreeMap<String, i64>,
    expanded_strings: BTreeMap<String, String>,
    strat_strings: BTreeMap<String, String>,
    script_counters: BTreeMap<String, i64>,
    tga_textures: BTreeMap<String, i64>,
    banners: BTreeMap<String, BannerSymbol>,
}

impl EopRuntime<NoopGameBackend> {
    pub fn new(mod_path: impl Into<PathBuf>) -> Self {
        Self::with_backend(mod_path, NoopGameBackend)
    }
}

impl<B: GameBackend> EopRuntime<B> {
    pub fn with_backend(mod_path: impl Into<PathBuf>, backend: B) -> Self {
        let mod_path = mod_path.into();
        let plugin_path = mod_path.join("eopData").join("eopScripts");
        Self {
            mod_path,
            plugin_path,
            game_version: 2,
            backend,
            log: Vec::new(),
            religion_index: BTreeMap::new(),
            culture_index: BTreeMap::new(),
            expanded_strings: BTreeMap::new(),
            strat_strings: BTreeMap::new(),
            script_counters: BTreeMap::new(),
            tga_textures: BTreeMap::new(),
            banners: BTreeMap::new(),
        }
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    pub fn mod_path(&self) -> &Path {
        &self.mod_path
    }

    pub fn plugin_path(&self) -> &Path {
        &self.plugin_path
    }

    pub fn game_version(&self) -> i64 {
        self.game_version
    }

    pub fn set_plugin_path(&mut self, plugin_path: impl Into<PathBuf>) {
        self.plugin_path = plugin_path.into();
    }

    pub fn set_game_version(&mut self, game_version: i64) {
        self.game_version = game_version;
    }

    pub fn log_entries(&self) -> &[String] {
        &self.log
    }

    pub fn set_religion_index(&mut self, name: impl Into<String>, index: i64) {
        self.religion_index.insert(name.into(), index);
    }

    pub fn set_culture_index(&mut self, name: impl Into<String>, index: i64) {
        self.culture_index.insert(name.into(), index);
    }

    pub fn seed_expanded_string(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.expanded_strings.insert(key.into(), value.into());
    }

    pub fn seed_strat_string(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.strat_strings.insert(key.into(), value.into());
    }

    pub fn seed_script_counter(&mut self, name: impl Into<String>, value: i64) {
        self.script_counters.insert(name.into(), value);
    }

    pub fn seed_tga_texture(&mut self, file_path: impl Into<String>, texture_index: i64) {
        self.tga_textures.insert(file_path.into(), texture_index);
    }

    pub fn banner_symbol(&self, name: &str) -> Option<&BannerSymbol> {
        self.banners.get(name)
    }

    pub fn call(&mut self, lua_path: &str, args: &[LuaValue]) -> Result<Vec<LuaValue>, EopError> {
        let contract = contract_for(lua_path).ok_or_else(|| EopError::UnknownFunction {
            lua_path: lua_path.to_owned(),
        })?;
        expect_arity(lua_path, contract.params.len(), args.len())?;

        match lua_path {
            "M2TWEOP.getModPath" => Ok(vec![LuaValue::String(self.mod_path.display().to_string())]),
            "M2TWEOP.getModFolderName" => Ok(vec![LuaValue::String(self.mod_folder_name())]),
            "M2TWEOP.getPluginPath" => Ok(vec![LuaValue::String(
                self.plugin_path.display().to_string(),
            )]),
            "M2TWEOP.getGameVersion" => Ok(vec![LuaValue::Integer(self.game_version)]),
            "M2TWEOP.logGame" => {
                let message = expect_string(lua_path, args, 0)?;
                self.log.push(message.to_owned());
                Ok(Vec::new())
            }
            "M2TWEOP.getReligion" => {
                let name = expect_string(lua_path, args, 0)?;
                Ok(vec![LuaValue::Integer(self.lookup_religion(name))])
            }
            "M2TWEOP.getCultureID" => {
                let name = expect_string(lua_path, args, 0)?;
                Ok(vec![LuaValue::Integer(self.lookup_culture(name))])
            }
            "M2TWEOP.copyFile" => {
                let from = expect_string(lua_path, args, 0)?;
                let to = expect_string(lua_path, args, 1)?;
                self.copy_file(lua_path, Path::new(from), Path::new(to))?;
                Ok(Vec::new())
            }
            "M2TWEOP.setExpandedString" => {
                let key = expect_string(lua_path, args, 0)?;
                let value = expect_string(lua_path, args, 1)?;
                if let Some(existing) = self.expanded_strings.get_mut(key) {
                    *existing = value.to_owned();
                } else {
                    self.log
                        .push(format!("setExpandedString: Could not find key {key}"));
                }
                Ok(Vec::new())
            }
            "M2TWEOP.getExpandedString" => {
                let key = expect_string(lua_path, args, 0)?;
                let value = self.expanded_strings.get(key).cloned().unwrap_or_else(|| {
                    self.log
                        .push(format!("getExpandedString: Could not find key {key}"));
                    String::new()
                });
                Ok(vec![LuaValue::String(value)])
            }
            "M2TWEOP.setStratString" => {
                let key = expect_string(lua_path, args, 0)?;
                let value = expect_string(lua_path, args, 1)?;
                if let Some(existing) = self.strat_strings.get_mut(key) {
                    *existing = value.to_owned();
                } else {
                    self.log
                        .push(format!("setStratString: Could not find key {key}"));
                }
                Ok(Vec::new())
            }
            "M2TWEOP.getStratString" => {
                let key = expect_string(lua_path, args, 0)?;
                let value = self.strat_strings.get(key).cloned().unwrap_or_else(|| {
                    self.log
                        .push(format!("getStratString: Could not find key {key}"));
                    String::new()
                });
                Ok(vec![LuaValue::String(value)])
            }
            "M2TWEOP.setScriptCounter" => {
                let key = expect_string(lua_path, args, 0)?;
                let value = expect_int(lua_path, args, 1)?;
                if let Some(existing) = self.script_counters.get_mut(key) {
                    if *existing != value {
                        *existing = value;
                    }
                } else {
                    // Upstream falls back to scriptCommand("set_event_counter", ...).
                    // Delegate to the native command backend instead of silently
                    // inventing a model counter.
                    let command_args = format!("{key} {value}");
                    self.backend
                        .script_command("set_event_counter", &command_args)
                        .map_err(|error| map_backend_error(lua_path, error))?;
                }
                Ok(Vec::new())
            }
            "M2TWEOP.getScriptCounter" => {
                let key = expect_string(lua_path, args, 0)?;
                Ok(vec![LuaValue::Integer(
                    *self.script_counters.get(key).unwrap_or(&0),
                )])
            }
            "M2TWEOP.addBanner" => {
                let name = expect_string(lua_path, args, 0)?.to_owned();
                let file_path = expect_string(lua_path, args, 1)?.to_owned();
                let top_left_x = expect_float(lua_path, args, 2)?;
                let top_left_y = expect_float(lua_path, args, 3)?;
                let bottom_right_x = expect_float(lua_path, args, 4)?;
                let bottom_right_y = expect_float(lua_path, args, 5)?;
                if let Some(texture_index) = self.tga_textures.get(&file_path).copied() {
                    self.banners.insert(
                        name,
                        BannerSymbol {
                            file_path,
                            texture_index,
                            top_left_x,
                            top_left_y,
                            bottom_right_x,
                            bottom_right_y,
                        },
                    );
                }
                Ok(Vec::new())
            }
            "M2TWEOP.callConsole" => {
                let command = expect_string(lua_path, args, 0)?;
                let command_args = optional_string_arg(lua_path, args, 1)?;
                let error = self
                    .backend
                    .call_console(command, command_args)
                    .map_err(|error| map_backend_error(lua_path, error))?;
                Ok(vec![LuaValue::String(error)])
            }
            "M2TWEOP.scriptCommand" => {
                let command = expect_string(lua_path, args, 0)?;
                let command_args = optional_string_arg(lua_path, args, 1)?;
                self.backend
                    .script_command(command, command_args)
                    .map_err(|error| map_backend_error(lua_path, error))?;
                Ok(Vec::new())
            }
            "M2TWEOP.getRebelFaction" => {
                let _name = expect_string(lua_path, args, 0)?;
                Err(EopError::NativeHookRequired {
                    lua_path: lua_path.to_owned(),
                })
            }
            _ => Err(EopError::UnknownFunction {
                lua_path: lua_path.to_owned(),
            }),
        }
    }

    fn mod_folder_name(&self) -> String {
        self.mod_path
            .components()
            .next_back()
            .map(|component| component.as_os_str().to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    fn lookup_religion(&mut self, name: &str) -> i64 {
        if let Some(index) = self.religion_index.get(name) {
            *index
        } else {
            // Source reference: gameHelpers::getReligionN logs and returns -1 when the name
            // is absent from plugData::data.luaAll.religionIndex.
            self.log.push(format!(
                "getReligionN: Could not find religion index for name {name}"
            ));
            -1
        }
    }

    fn lookup_culture(&mut self, name: &str) -> i64 {
        if let Some(index) = self.culture_index.get(name) {
            *index
        } else {
            // Source reference: gameHelpers::getCultureN logs and returns -1 when the name
            // is absent from plugData::data.luaAll.cultureIndex.
            self.log.push(format!(
                "getCultureN: Could not find culture index for name {name}"
            ));
            -1
        }
    }

    fn copy_file(&mut self, lua_path: &str, from: &Path, to: &Path) -> Result<(), EopError> {
        if !from.exists() {
            self.log.push(format!(
                "M2TWEOP.copyFile: File not found: {}",
                from.display()
            ));
            return Ok(());
        }
        copy_recursive(from, to).map_err(|error| EopError::Io {
            lua_path: lua_path.to_owned(),
            message: error.to_string(),
        })
    }
}

fn map_backend_error(lua_path: &str, error: GameBackendError) -> EopError {
    match error {
        GameBackendError::NativeHookRequired => EopError::NativeHookRequired {
            lua_path: lua_path.to_owned(),
        },
        GameBackendError::Message(message) => EopError::NativeHookFailed {
            lua_path: lua_path.to_owned(),
            message,
        },
    }
}

fn copy_recursive(from: &Path, to: &Path) -> std::io::Result<()> {
    if from.is_dir() {
        fs::create_dir_all(to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            copy_recursive(&entry.path(), &to.join(entry.file_name()))?;
        }
    } else {
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(from, to)?;
    }
    Ok(())
}

fn expect_arity(lua_path: &str, expected: usize, actual: usize) -> Result<(), EopError> {
    let matches_expected = match lua_path {
        // Upstream binds both functions through sol::variadic_args. The docs
        // show a second string argument, but the C++ helpers pass an empty
        // string when Lua supplies only the command name.
        "M2TWEOP.callConsole" | "M2TWEOP.scriptCommand" => (1..=expected).contains(&actual),
        _ => expected == actual,
    };

    if matches_expected {
        Ok(())
    } else {
        Err(EopError::ArityMismatch {
            lua_path: lua_path.to_owned(),
            expected,
            actual,
        })
    }
}

fn expect_string<'a>(
    lua_path: &str,
    args: &'a [LuaValue],
    index: usize,
) -> Result<&'a str, EopError> {
    args[index].as_str().ok_or_else(|| EopError::TypeMismatch {
        lua_path: lua_path.to_owned(),
        index,
        expected: "string",
        actual: args[index].type_name(),
    })
}

fn optional_string_arg<'a>(
    lua_path: &str,
    args: &'a [LuaValue],
    index: usize,
) -> Result<&'a str, EopError> {
    if args.len() <= index {
        Ok("")
    } else {
        expect_string(lua_path, args, index)
    }
}

fn expect_int(lua_path: &str, args: &[LuaValue], index: usize) -> Result<i64, EopError> {
    args[index].as_i64().ok_or_else(|| EopError::TypeMismatch {
        lua_path: lua_path.to_owned(),
        index,
        expected: "int",
        actual: args[index].type_name(),
    })
}

fn expect_float(lua_path: &str, args: &[LuaValue], index: usize) -> Result<f64, EopError> {
    args[index].as_f64().ok_or_else(|| EopError::TypeMismatch {
        lua_path: lua_path.to_owned(),
        index,
        expected: "float",
        actual: args[index].type_name(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{GameBackend, GameBackendError};
    use tempfile::tempdir;

    #[derive(Debug, Default, Clone)]
    struct RecordingBackend {
        script_commands: Vec<(String, String)>,
        console_commands: Vec<(String, String)>,
    }

    impl GameBackend for RecordingBackend {
        fn script_command(&mut self, command: &str, args: &str) -> Result<(), GameBackendError> {
            self.script_commands
                .push((command.to_owned(), args.to_owned()));
            Ok(())
        }

        fn call_console(&mut self, command: &str, args: &str) -> Result<String, GameBackendError> {
            self.console_commands
                .push((command.to_owned(), args.to_owned()));
            Ok("console-ok".to_owned())
        }
    }

    #[test]
    fn registry_uses_exact_upstream_lua_paths() {
        assert_eq!(
            contract_for("M2TWEOP.getModPath").unwrap().returns[0].lua_type,
            "string"
        );
        assert_eq!(
            contract_for("M2TWEOP.setExpandedString")
                .unwrap()
                .params
                .len(),
            2
        );
        assert_eq!(
            contract_for("M2TWEOP.setExpandedString").unwrap().status,
            ImplementationStatus::ImplementedModelState
        );
        assert!(contract_for("M2TWEOP.setexpandedstring").is_none());
        assert_eq!(
            contract_for("M2TWEOP.callConsole").unwrap().returns[0].lua_type,
            "string"
        );
    }

    #[test]
    fn contract_summary_counts_implemented_and_native_hook_surface() {
        let summary = contract_summary();

        assert_eq!(summary.total, contract_registry().len());
        assert_eq!(summary.implemented_pure_state, 5);
        assert_eq!(summary.implemented_model_state, 9);
        assert_eq!(summary.implemented_host_io, 1);
        assert_eq!(summary.implemented_count(), 15);
        assert_eq!(summary.native_hook_required, 3);
        assert_eq!(summary.pending_contract, 0);
    }

    #[test]
    fn mod_path_contract_matches_eop_shape() {
        let mut runtime = EopRuntime::new("/game/mods/AGO_V3");

        assert_eq!(
            runtime.call("M2TWEOP.getModPath", &[]).unwrap(),
            vec![LuaValue::String("/game/mods/AGO_V3".to_owned())]
        );
        assert_eq!(
            runtime.call("M2TWEOP.getModFolderName", &[]).unwrap(),
            vec![LuaValue::String("AGO_V3".to_owned())]
        );
    }

    #[test]
    fn plugin_path_and_game_version_are_runtime_state() {
        let mut runtime = EopRuntime::new("/game/mods/AGO_V3");

        assert_eq!(
            runtime.call("M2TWEOP.getPluginPath", &[]).unwrap(),
            vec![LuaValue::String(
                "/game/mods/AGO_V3/eopData/eopScripts".to_owned()
            )]
        );
        assert_eq!(
            runtime.call("M2TWEOP.getGameVersion", &[]).unwrap(),
            vec![LuaValue::Integer(2)]
        );
        runtime.set_plugin_path("/custom/plugin");
        runtime.set_game_version(1);
        assert_eq!(
            runtime.call("M2TWEOP.getPluginPath", &[]).unwrap(),
            vec![LuaValue::String("/custom/plugin".to_owned())]
        );
        assert_eq!(
            runtime.call("M2TWEOP.getGameVersion", &[]).unwrap(),
            vec![LuaValue::Integer(1)]
        );
    }

    #[test]
    fn log_game_records_messages_without_return_values() {
        let mut runtime = EopRuntime::new("/game/mods/AGO_V3");

        assert_eq!(
            runtime
                .call("M2TWEOP.logGame", &["hello eop".into()])
                .unwrap(),
            Vec::<LuaValue>::new()
        );
        assert_eq!(runtime.log_entries(), &["hello eop".to_owned()]);
    }

    #[test]
    fn religion_and_culture_indexes_are_source_faithful_state_lookups() {
        let mut runtime = EopRuntime::new("/game/mods/AGO_V3");

        runtime.set_religion_index("catholic", 0);
        runtime.set_culture_index("southern_european", 3);

        assert_eq!(
            runtime
                .call("M2TWEOP.getReligion", &["catholic".into()])
                .unwrap(),
            vec![LuaValue::Integer(0)]
        );
        assert_eq!(
            runtime
                .call("M2TWEOP.getCultureID", &["southern_european".into()])
                .unwrap(),
            vec![LuaValue::Integer(3)]
        );
        assert_eq!(
            runtime
                .call("M2TWEOP.getReligion", &["unknown".into()])
                .unwrap(),
            vec![LuaValue::Integer(-1)]
        );
        assert_eq!(
            runtime
                .call("M2TWEOP.getCultureID", &["unknown".into()])
                .unwrap(),
            vec![LuaValue::Integer(-1)]
        );
        assert!(runtime
            .log_entries()
            .iter()
            .any(|entry| entry == "getReligionN: Could not find religion index for name unknown"));
        assert!(runtime
            .log_entries()
            .iter()
            .any(|entry| entry == "getCultureN: Could not find culture index for name unknown"));
    }

    #[test]
    fn copy_file_matches_eop_missing_source_noop_and_overwrite_shape() {
        let tmp = tempdir().unwrap();
        let mut runtime = EopRuntime::new(tmp.path().join("mods/AGO_V3"));
        let source = tmp.path().join("source.txt");
        let dest = tmp.path().join("nested/dest.txt");
        let missing = tmp.path().join("missing.txt");

        runtime
            .call(
                "M2TWEOP.copyFile",
                &[
                    missing.display().to_string().into(),
                    dest.display().to_string().into(),
                ],
            )
            .unwrap();
        assert!(!dest.exists());
        assert_eq!(
            runtime.log_entries(),
            &[format!(
                "M2TWEOP.copyFile: File not found: {}",
                missing.display()
            )]
        );

        fs::write(&source, "first").unwrap();
        runtime
            .call(
                "M2TWEOP.copyFile",
                &[
                    source.display().to_string().into(),
                    dest.display().to_string().into(),
                ],
            )
            .unwrap();
        assert_eq!(fs::read_to_string(&dest).unwrap(), "first");

        fs::write(&source, "second").unwrap();
        runtime
            .call(
                "M2TWEOP.copyFile",
                &[
                    source.display().to_string().into(),
                    dest.display().to_string().into(),
                ],
            )
            .unwrap();
        assert_eq!(fs::read_to_string(&dest).unwrap(), "second");
    }

    #[test]
    fn expanded_and_strat_strings_are_seeded_model_tables() {
        let mut runtime = EopRuntime::new("/game/mods/AGO_V3");

        assert_eq!(
            runtime
                .call("M2TWEOP.getExpandedString", &["missing".into()])
                .unwrap(),
            vec![LuaValue::String(String::new())]
        );
        assert!(runtime
            .log_entries()
            .iter()
            .any(|entry| entry == "getExpandedString: Could not find key missing"));

        runtime
            .call(
                "M2TWEOP.setExpandedString",
                &["EMT_KEY".into(), "Ignored".into()],
            )
            .unwrap();
        assert_eq!(
            runtime
                .call("M2TWEOP.getExpandedString", &["EMT_KEY".into()])
                .unwrap(),
            vec![LuaValue::String(String::new())]
        );

        runtime.seed_expanded_string("EMT_KEY", "Initial");
        runtime
            .call(
                "M2TWEOP.setExpandedString",
                &["EMT_KEY".into(), "Value".into()],
            )
            .unwrap();
        assert_eq!(
            runtime
                .call("M2TWEOP.getExpandedString", &["EMT_KEY".into()])
                .unwrap(),
            vec![LuaValue::String("Value".to_owned())]
        );

        runtime
            .call(
                "M2TWEOP.setStratString",
                &["SMT_KEY".into(), "Ignored".into()],
            )
            .unwrap();
        assert_eq!(
            runtime
                .call("M2TWEOP.getStratString", &["SMT_KEY".into()])
                .unwrap(),
            vec![LuaValue::String(String::new())]
        );

        runtime.seed_strat_string("SMT_KEY", "Initial");
        runtime
            .call(
                "M2TWEOP.setStratString",
                &["SMT_KEY".into(), "Strat".into()],
            )
            .unwrap();
        assert_eq!(
            runtime
                .call("M2TWEOP.getStratString", &["SMT_KEY".into()])
                .unwrap(),
            vec![LuaValue::String("Strat".to_owned())]
        );
    }

    #[test]
    fn script_counters_default_to_zero_and_missing_set_requires_native_command() {
        let mut runtime = EopRuntime::new("/game/mods/AGO_V3");

        assert_eq!(
            runtime
                .call("M2TWEOP.getScriptCounter", &["counter".into()])
                .unwrap(),
            vec![LuaValue::Integer(0)]
        );
        assert!(matches!(
            runtime.call(
                "M2TWEOP.setScriptCounter",
                &["counter".into(), LuaValue::Integer(25)]
            ),
            Err(EopError::NativeHookRequired { .. })
        ));

        runtime.seed_script_counter("counter", 0);
        runtime
            .call(
                "M2TWEOP.setScriptCounter",
                &["counter".into(), LuaValue::Integer(25)],
            )
            .unwrap();
        assert_eq!(
            runtime
                .call("M2TWEOP.getScriptCounter", &["counter".into()])
                .unwrap(),
            vec![LuaValue::Integer(25)]
        );
    }

    #[test]
    fn add_banner_matches_seeded_tga_database_noop_and_insert_shape() {
        let mut runtime = EopRuntime::new("/game/mods/AGO_V3");

        runtime
            .call(
                "M2TWEOP.addBanner",
                &[
                    "Bandits_Banner".into(),
                    "mods/ago_beta/data/banners/symbols10.tga".into(),
                    LuaValue::Number(0.0),
                    LuaValue::Number(0.0),
                    LuaValue::Number(0.5),
                    LuaValue::Number(0.5),
                ],
            )
            .unwrap();
        assert!(runtime.banner_symbol("Bandits_Banner").is_none());

        runtime.seed_tga_texture("mods/ago_beta/data/banners/symbols10.tga", 42);
        runtime
            .call(
                "M2TWEOP.addBanner",
                &[
                    "Bandits_Banner".into(),
                    "mods/ago_beta/data/banners/symbols10.tga".into(),
                    LuaValue::Number(0.0),
                    LuaValue::Number(0.0),
                    LuaValue::Number(0.5),
                    LuaValue::Number(0.5),
                ],
            )
            .unwrap();

        let banner = runtime.banner_symbol("Bandits_Banner").unwrap();
        assert_eq!(banner.texture_index, 42);
        assert_eq!(banner.file_path, "mods/ago_beta/data/banners/symbols10.tga");
        assert_eq!(banner.top_left_x, 0.0);
        assert_eq!(banner.top_left_y, 0.0);
        assert_eq!(banner.bottom_right_x, 0.5);
        assert_eq!(banner.bottom_right_y, 0.5);
    }

    #[test]
    fn add_banner_validates_float_argument_shape() {
        let mut runtime = EopRuntime::new("/game/mods/AGO_V3");

        assert!(matches!(
            runtime.call(
                "M2TWEOP.addBanner",
                &[
                    "Bandits_Banner".into(),
                    "mods/ago_beta/data/banners/symbols10.tga".into(),
                    LuaValue::String("not-a-number".into()),
                    LuaValue::Number(0.0),
                    LuaValue::Number(0.5),
                    LuaValue::Number(0.5),
                ],
            ),
            Err(EopError::TypeMismatch {
                expected: "float",
                ..
            })
        ));
    }

    #[test]
    fn script_command_delegates_to_backend_with_exact_two_string_shape() {
        let mut runtime =
            EopRuntime::with_backend("/game/mods/AGO_V3", RecordingBackend::default());

        runtime
            .call(
                "M2TWEOP.scriptCommand",
                &["send_character_off_map".into(), "Rufus".into()],
            )
            .unwrap();

        assert_eq!(
            runtime.backend().script_commands,
            vec![("send_character_off_map".to_owned(), "Rufus".to_owned())]
        );
    }

    #[test]
    fn script_command_accepts_missing_args_as_empty_string_like_upstream() {
        let mut runtime =
            EopRuntime::with_backend("/game/mods/AGO_V3", RecordingBackend::default());

        runtime
            .call("M2TWEOP.scriptCommand", &["disable_shortcuts".into()])
            .unwrap();

        assert_eq!(
            runtime.backend().script_commands,
            vec![("disable_shortcuts".to_owned(), String::new())]
        );
    }

    #[test]
    fn call_console_delegates_to_backend_and_returns_error_string() {
        let mut runtime =
            EopRuntime::with_backend("/game/mods/AGO_V3", RecordingBackend::default());

        assert_eq!(
            runtime
                .call("M2TWEOP.callConsole", &["reset_display".into()])
                .unwrap(),
            vec![LuaValue::String("console-ok".to_owned())]
        );
        assert_eq!(
            runtime.backend().console_commands,
            vec![("reset_display".to_owned(), String::new())]
        );

        assert_eq!(
            runtime
                .call("M2TWEOP.callConsole", &["season".into(), "winter".into()])
                .unwrap(),
            vec![LuaValue::String("console-ok".to_owned())]
        );
        assert_eq!(
            runtime.backend().console_commands[1],
            ("season".to_owned(), "winter".to_owned())
        );
    }

    #[test]
    fn call_console_default_backend_requires_native_hook() {
        let mut runtime = EopRuntime::new("/game/mods/AGO_V3");

        assert!(matches!(
            runtime.call("M2TWEOP.callConsole", &["reset_display".into()]),
            Err(EopError::NativeHookRequired { .. })
        ));
    }

    #[test]
    fn missing_script_counter_set_delegates_to_backend_set_event_counter() {
        let mut runtime =
            EopRuntime::with_backend("/game/mods/AGO_V3", RecordingBackend::default());

        runtime
            .call(
                "M2TWEOP.setScriptCounter",
                &["SomeCounter".into(), LuaValue::Integer(25)],
            )
            .unwrap();

        assert_eq!(
            runtime.backend().script_commands,
            vec![("set_event_counter".to_owned(), "SomeCounter 25".to_owned())]
        );
        assert_eq!(
            runtime
                .call("M2TWEOP.getScriptCounter", &["SomeCounter".into()])
                .unwrap(),
            vec![LuaValue::Integer(0)]
        );
    }

    #[test]
    fn validates_exact_arity_and_argument_types() {
        let mut runtime = EopRuntime::new("/game/mods/AGO_V3");

        assert!(matches!(
            runtime.call("M2TWEOP.getModPath", &["extra".into()]),
            Err(EopError::ArityMismatch { .. })
        ));
        assert!(matches!(
            runtime.call(
                "M2TWEOP.setExpandedString",
                &[LuaValue::Integer(1), "value".into()]
            ),
            Err(EopError::TypeMismatch { .. })
        ));
    }

    #[test]
    fn known_native_hook_contracts_are_not_silently_stubbed() {
        let mut runtime = EopRuntime::new("/game/mods/AGO_V3");

        assert!(matches!(
            runtime.call("M2TWEOP.getRebelFaction", &["Leofthiuda".into()]),
            Err(EopError::NativeHookRequired { .. })
        ));
    }
}
