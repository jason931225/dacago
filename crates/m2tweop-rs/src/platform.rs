use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessArchitecture {
    X86_64,
    Arm64,
    Universal,
    Unknown,
}

impl ProcessArchitecture {
    pub fn apple_darwin_hook_target(self) -> &'static str {
        match self {
            ProcessArchitecture::X86_64 => "x86_64-apple-darwin",
            ProcessArchitecture::Arm64 => "aarch64-apple-darwin",
            ProcessArchitecture::Universal => "universal2-apple-darwin",
            ProcessArchitecture::Unknown => "unknown-apple-darwin",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RendererBackendKind {
    MacMetal,
    WindowsD3D9Proxy,
    LinuxFeralOpenGl,
    LinuxProtonD3D9Dxvk,
    PendingRuntimeProbe,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacOsBackendPlan {
    pub renderer: RendererBackendKind,
    pub in_process_target: &'static str,
    pub can_inject_arm64: bool,
    pub can_use_dyld_interpose_path: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MacOsFeralProbe {
    pub executable_arch: ProcessArchitecture,
    pub links_metal_framework: bool,
    pub ships_metal_library: bool,
    pub has_metal_symbols: bool,
    pub hardened_runtime: bool,
    pub allows_dyld_environment_variables: bool,
    pub disables_library_validation: bool,
    pub allows_unsigned_executable_memory: bool,
}

impl MacOsFeralProbe {
    pub fn backend_plan(self) -> MacOsBackendPlan {
        let has_metal_runtime_evidence =
            self.links_metal_framework && (self.ships_metal_library || self.has_metal_symbols);
        let renderer = if has_metal_runtime_evidence {
            RendererBackendKind::MacMetal
        } else {
            RendererBackendKind::PendingRuntimeProbe
        };

        MacOsBackendPlan {
            renderer,
            in_process_target: self.executable_arch.apple_darwin_hook_target(),
            can_inject_arm64: matches!(
                self.executable_arch,
                ProcessArchitecture::Arm64 | ProcessArchitecture::Universal
            ),
            can_use_dyld_interpose_path: self.allows_dyld_environment_variables
                && self.disables_library_validation,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralLaunchCommand {
    app_bundle: PathBuf,
    mod_path: String,
}

impl FeralLaunchCommand {
    pub fn new(app_bundle: PathBuf, mod_path: impl Into<String>) -> Self {
        Self {
            app_bundle,
            mod_path: mod_path.into(),
        }
    }

    pub fn argv(&self) -> Vec<String> {
        vec![
            "open".to_owned(),
            "-n".to_owned(),
            self.app_bundle.display().to_string(),
            "--args".to_owned(),
            format!("--features.mod={}", self.mod_path),
        ]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralDyldInsertLaunchCommand {
    app_bundle: PathBuf,
    mod_path: String,
    dylib_path: PathBuf,
    runtime_log_path: PathBuf,
}

impl FeralDyldInsertLaunchCommand {
    pub fn new(
        app_bundle: PathBuf,
        mod_path: impl Into<String>,
        dylib_path: PathBuf,
        runtime_log_path: PathBuf,
    ) -> Self {
        Self {
            app_bundle,
            mod_path: mod_path.into(),
            dylib_path,
            runtime_log_path,
        }
    }

    pub fn argv(&self) -> Vec<String> {
        vec![
            "open".to_owned(),
            "-n".to_owned(),
            "--env".to_owned(),
            format!("M2TWEOP_MACOS_LOG={}", self.runtime_log_path.display()),
            "--env".to_owned(),
            format!("DYLD_INSERT_LIBRARIES={}", self.dylib_path.display()),
            self.app_bundle.display().to_string(),
            "--args".to_owned(),
            format!("--features.mod={}", self.mod_path),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn macos_feral_probe_selects_metal_and_x86_64_hook_target() {
        let probe = MacOsFeralProbe {
            executable_arch: ProcessArchitecture::X86_64,
            links_metal_framework: true,
            ships_metal_library: true,
            has_metal_symbols: true,
            hardened_runtime: true,
            allows_dyld_environment_variables: true,
            disables_library_validation: true,
            allows_unsigned_executable_memory: true,
        };

        let plan = probe.backend_plan();

        assert_eq!(plan.renderer, RendererBackendKind::MacMetal);
        assert_eq!(plan.in_process_target, "x86_64-apple-darwin");
        assert!(!plan.can_inject_arm64);
        assert!(plan.can_use_dyld_interpose_path);
    }

    #[test]
    fn macos_feral_probe_does_not_claim_metal_without_renderer_evidence() {
        let probe = MacOsFeralProbe {
            executable_arch: ProcessArchitecture::X86_64,
            links_metal_framework: false,
            ships_metal_library: false,
            has_metal_symbols: false,
            hardened_runtime: true,
            allows_dyld_environment_variables: true,
            disables_library_validation: true,
            allows_unsigned_executable_memory: true,
        };

        let plan = probe.backend_plan();

        assert_eq!(plan.renderer, RendererBackendKind::PendingRuntimeProbe);
        assert_eq!(plan.in_process_target, "x86_64-apple-darwin");
    }

    #[test]
    fn feral_launch_command_matches_native_mod_argument_shape() {
        let command = FeralLaunchCommand::new(
            PathBuf::from("/Steam/Medieval II Total War.app"),
            "mods/AGO_V3",
        );

        assert_eq!(
            command.argv(),
            vec![
                "open",
                "-n",
                "/Steam/Medieval II Total War.app",
                "--args",
                "--features.mod=mods/AGO_V3"
            ]
        );
    }

    #[test]
    fn feral_dyld_insert_command_passes_runtime_env_before_app_path() {
        let command = FeralDyldInsertLaunchCommand::new(
            PathBuf::from("/Steam/Medieval II Total War.app"),
            "mods/AGO_V3",
            PathBuf::from("/tmp/libm2tweop_macos.dylib"),
            PathBuf::from("/tmp/m2tweop.log"),
        );

        assert_eq!(
            command.argv(),
            vec![
                "open",
                "-n",
                "--env",
                "M2TWEOP_MACOS_LOG=/tmp/m2tweop.log",
                "--env",
                "DYLD_INSERT_LIBRARIES=/tmp/libm2tweop_macos.dylib",
                "/Steam/Medieval II Total War.app",
                "--args",
                "--features.mod=mods/AGO_V3"
            ]
        );
    }
}
