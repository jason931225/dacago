//! macOS/Feral in-process runtime entrypoint for the Rust M2TWEOP port.
//!
//! This crate deliberately starts as a tiny, verifiable `cdylib`: it can be
//! compiled for the current Feral process architecture (`x86_64-apple-darwin`),
//! loaded with dyld, and queried through stable C ABI symbols. EOP behavior is
//! still implemented in `m2tweop-rs`; this crate is the macOS process boundary.
//!
//! Source basis:
//! - Rust Reference: `cdylib` creates a dynamic system library (`*.dylib` on macOS).
//! - rustc book: `x86_64-apple-darwin` is macOS on 64-bit x86, and x86 binaries
//!   can run on Apple Silicon through Rosetta.
//! - Apple Dynamic Library Programming Topics: dynamic libraries can be loaded
//!   when an app launches or at runtime, and `otool -L` inspects dependencies.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{c_char, c_void};
use std::fs::OpenOptions;
use std::io::Write;
use std::os::raw::c_int;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Once;

use m2tweop_rs::backend::{GameBackend, GameBackendError};
use m2tweop_rs::contract_summary;
use m2tweop_rs::platform::{FeralDyldInsertLaunchCommand, FeralLaunchCommand, ProcessArchitecture};
use m2tweop_rs::EopRuntime;

const ABI_VERSION: u32 = 1;
const TARGET_TRIPLE: &[u8] = b"x86_64-apple-darwin\0";
const RUNTIME_NAME: &[u8] = b"m2tweop-macos\0";
const LOG_ENV: &str = "M2TWEOP_MACOS_LOG";
const HOOK_MODE_ENV: &str = "M2TWEOP_MACOS_HOOK_MODE";
const HOOK_REPORT_ENV: &str = "M2TWEOP_MACOS_HOOK_REPORT";
const HOOK_GAME_BIN_ENV: &str = "M2TWEOP_MACOS_GAME_BIN";
const HOOK_SCRIPT_COMMAND_ENV: &str = "M2TWEOP_MACOS_SCRIPT_COMMAND";
const HOOK_SCRIPT_ARGS_ENV: &str = "M2TWEOP_MACOS_SCRIPT_ARGS";
const DEFAULT_LOG: &str = "/tmp/m2tweop-macos-runtime.log";
const MH_MAGIC_64_LE: &[u8; 4] = b"\xcf\xfa\xed\xfe";
const CPU_TYPE_X86_64_LE: &[u8; 4] = b"\x07\x00\x00\x01";
const CPU_TYPE_ARM64_LE: &[u8; 4] = b"\x0c\x00\x00\x01";
const MACH_HEADER_64_SIZE: usize = 32;
const LOAD_COMMAND_SIZE: usize = 8;
const SEGMENT_COMMAND_64_SIZE: usize = 72;
const SECTION_64_SIZE: usize = 80;
const LINKEDIT_DATA_COMMAND_SIZE: usize = 16;
const LC_SEGMENT_64: u32 = 0x19;
const LC_FUNCTION_STARTS: u32 = 0x26;
const S_ATTR_PURE_INSTRUCTIONS: u32 = 0x8000_0000;
const S_ATTR_SOME_INSTRUCTIONS: u32 = 0x0000_0400;
const MAX_RIP_XREFS_PER_ANCHOR: usize = 16;
const NEARBY_CALL_SCAN_BYTES: usize = 96;
const MAX_NEARBY_CALLS_PER_XREF: usize = 8;
const CALL_ARGUMENT_SCAN_BYTES: usize = 96;
const MAX_CALL_ARGUMENT_XREFS: usize = 8;
const MAX_CALL_ARGUMENT_SETUPS: usize = 8;
const MAX_STAGED_STRING_XREFS: usize = 8;
const MAX_STAGED_LOAD_TO_STORE_BYTES: usize = 16;
const MAX_TABLE_ENTRY_BYTES: u64 = 0x40;
const MAX_TABLE_ENTRY_IMMEDIATE_FIELDS: usize = 8;
const MAX_TABLE_ENTRY_REGISTER_FIELDS: usize = 8;
const MAX_HELPER_REGISTER_MOVES: usize = 32;
const MAX_HELPER_MEMORY_ACCESSES: usize = 32;
const MAX_HELPER_STRING_XREFS: usize = 32;
const MAX_HELPER_RELATIVE_CALLS: usize = 32;
const MAX_HELPER_STRING_PREVIEW_BYTES: usize = 96;
const EOP_CONSOLE_ERROR_BUFFER_LEN: usize = 100;
const EOP_CONSOLE_ERROR_FALLBACK: &str = "error";
const SCRIPT_HANDLER_ABI_SCAN_BYTES: usize = 0x80;
const SCRIPT_OBJECT_FACTORY_ABI_SCAN_BYTES: usize = 0x160;
const SCRIPT_PARSER_PATH_ABI_SCAN_BYTES: usize = 0x160;
const SCRIPT_PARSER_PATH_HELPER_SCAN_BYTES: usize = 0x80;
const SCRIPT_REGISTRY_ABI_SCAN_BYTES: usize = 0x180;
const SCRIPT_REGISTRY_HEADER_BYTES: usize = 0x10;
const SCRIPT_REGISTRY_CAPACITY_OFFSET: usize = 0x0;
const SCRIPT_REGISTRY_ENTRIES_POINTER_OFFSET: usize = 0x8;
const SCRIPT_REGISTRY_ENTRY_STRIDE_BYTES: usize = 0x18;
const SCRIPT_REGISTRY_ENTRY_NAME_OFFSET: usize = 0x0;
const SCRIPT_REGISTRY_ENTRY_CLASS_POINTER_OFFSET: usize = 0x8;
const SCRIPT_REGISTRY_ENTRY_HANDLER_FACTORY_OFFSET: usize = 0x10;
const MAX_SCRIPT_REGISTRY_ENTRIES: usize = 4096;
const MAX_SCRIPT_COMMAND_NAME_BYTES: usize = 256;
const FERAL_FAKE_TEXT_SENTINEL_VALUE: i32 = 1_814_981_889;
const FERAL_SCRIPT_LUA_COMMAND_PATH: &str = "luaCommand";
const FERAL_SCRIPT_INVOCATION_READINESS_SIZING_BASE_VMADDR: u64 = 0x7100_0000;
const FERAL_SCRIPT_READINESS_LUA_PATH: &str = "M2TWEOP.setScriptCounter";
const FERAL_SCRIPT_READINESS_COMMAND_NAME: &str = "set_event_counter";
const FERAL_SCRIPT_READINESS_ROUTE_COMMAND_NAME: &str = "CounterName";
const FERAL_SCRIPT_READINESS_ARGS: &str = "CounterName 25";
const FERAL_SCRIPT_READINESS_POLL_ATTEMPTS: usize = 20;
const FERAL_SCRIPT_READINESS_POLL_INTERVAL_MS: u64 = 1_000;
// Source projection plus Feral constructor evidence:
// upstream `fakeTextInput` writes N1814981889 after `lineNumber`, while the
// Feral x86_64 base constructor reads offset 0x38 as an optional qword pointer.
// Keep the source sentinel at 0x34 and the 0x38 qword zeroed for this path.
const FERAL_FAKE_TEXT_SENTINEL_OFFSET: usize = 0x34;
const FERAL_FAKE_TEXT_ZERO_SENTINEL_OFFSET: usize = 0x38;
const FERAL_INLINE_UNICODE_REFCOUNT_OFFSET: usize = 0x0;
const FERAL_INLINE_UNICODE_LENGTH_OFFSET: usize = 0x2;
const FERAL_INLINE_UNICODE_CAPACITY_OFFSET: usize = 0x4;
const FERAL_INLINE_UNICODE_BUFFER_OFFSET: usize = 0x6;
const FERAL_SCRIPT_INVOCATION_ALLOCATION_ALIGNMENT: u64 = 8;
const X86_64_ABSOLUTE_JUMP_BYTES: usize = 12;
// Source: Apple SDK `mach/vm_prot.h` defines VM_PROT_WRITE as 0x02.
const MACH_VM_PROT_WRITE: i32 = 0x02;
#[cfg(target_os = "macos")]
const PROT_READ: c_int = 0x01;
#[cfg(target_os = "macos")]
const PROT_WRITE: c_int = 0x02;
#[cfg(target_os = "macos")]
const PROT_EXEC: c_int = 0x04;
#[cfg(target_os = "macos")]
const MAP_PRIVATE: c_int = 0x0002;
#[cfg(target_os = "macos")]
const MAP_ANON: c_int = 0x1000;
#[cfg(target_os = "macos")]
const KERN_SUCCESS: c_int = 0;
#[cfg(target_os = "macos")]
const FALSE: c_int = 0;

#[cfg(any(target_os = "macos", target_os = "linux"))]
unsafe extern "C" {
    fn getpagesize() -> c_int;
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn _dyld_image_count() -> u32;
    fn _dyld_get_image_name(image_index: u32) -> *const c_char;
    fn _dyld_get_image_vmaddr_slide(image_index: u32) -> isize;
    fn mmap(
        addr: *mut c_void,
        len: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        offset: i64,
    ) -> *mut c_void;
    fn mprotect(addr: *mut c_void, len: usize, prot: c_int) -> c_int;
    // Source basis: Apple SDK `mach/mach_init.h` defines
    // `mach_task_self()` as `mach_task_self_`, and `mach/mach_vm.h`
    // declares `mach_vm_protect(vm_map_t, mach_vm_address_t,
    // mach_vm_size_t, boolean_t, vm_prot_t)`.
    static mach_task_self_: u32;
    fn mach_vm_protect(
        target_task: u32,
        address: u64,
        size: u64,
        set_maximum: c_int,
        new_protection: c_int,
    ) -> c_int;
    fn munmap(addr: *mut c_void, len: usize) -> c_int;
}

pub const REQUIRED_COMMAND_ANCHORS: &[&str] = &[
    "set_event_counter",
    "console_command",
    "reset_display",
    "message_collation_set",
    "disable_shortcuts",
    "call_object_shortcut",
];

pub const OPTIONAL_COMMAND_ANCHORS: &[&str] =
    &["season", "kill_faction", "add_money", "create_unit"];

pub const STRUCTURAL_HOOK_ANCHORS: &[&str] = &[
    "N6SCRIPT17SET_EVENT_COUNTERE",
    "N6SCRIPT15CONSOLE_COMMANDE",
    "documentation/console_commands.txt",
    "## MedievalShell console command listing ##",
    "EnableConsoleShell",
];

static INIT_ONCE: Once = Once::new();
static COMMAND_REGISTRATION_SHIM_INVOCATIONS: AtomicUsize = AtomicUsize::new(0);
static CONSOLE_TABLE_REGISTRATION_SHIM_INVOCATIONS: AtomicUsize = AtomicUsize::new(0);
static COMMAND_REGISTRATION_CALL_THROUGH: AtomicUsize = AtomicUsize::new(0);
static CONSOLE_TABLE_REGISTRATION_CALL_THROUGH: AtomicUsize = AtomicUsize::new(0);

#[used]
#[cfg_attr(target_os = "macos", link_section = "__DATA,__mod_init_func")]
static M2TWEOP_MACOS_INIT: extern "C" fn() = m2tweop_macos_runtime_loaded;

#[no_mangle]
pub extern "C" fn m2tweop_macos_runtime_abi_version() -> u32 {
    ABI_VERSION
}

#[no_mangle]
pub extern "C" fn m2tweop_macos_runtime_name() -> *const c_char {
    RUNTIME_NAME.as_ptr().cast()
}

#[no_mangle]
pub extern "C" fn m2tweop_macos_runtime_target_triple() -> *const c_char {
    TARGET_TRIPLE.as_ptr().cast()
}

#[no_mangle]
pub extern "C" fn m2tweop_macos_runtime_loaded() {
    INIT_ONCE.call_once(|| {
        let _ = write_load_marker(load_marker_path());
    });
}

#[no_mangle]
/// Command-registration shim entrypoint for future Feral helper interposition.
///
/// # Safety
///
/// The raw pointers and configured call-through trampoline must match the
/// Feral command-registration helper ABI. Calling this with invalid pointers or
/// after configuring an invalid trampoline address is undefined behavior.
pub unsafe extern "C" fn m2tweop_macos_noop_command_registration_shim(
    registration_context: *mut c_void,
    command_name: *const c_char,
    handler_function: *const c_void,
) {
    COMMAND_REGISTRATION_SHIM_INVOCATIONS.fetch_add(1, Ordering::Relaxed);
    let call_through = COMMAND_REGISTRATION_CALL_THROUGH.load(Ordering::Acquire);
    if call_through != 0 {
        unsafe {
            call_command_registration_original(
                call_through,
                registration_context,
                command_name,
                handler_function,
            );
        }
    }
}

#[no_mangle]
/// Console-table-registration shim entrypoint for future Feral helper
/// interposition.
///
/// # Safety
///
/// The raw pointers and configured call-through trampoline must match the
/// Feral console/table-registration helper ABI. Calling this with invalid
/// pointers or after configuring an invalid trampoline address is undefined
/// behavior.
pub unsafe extern "C" fn m2tweop_macos_noop_console_table_registration_shim(
    console_context: *mut c_void,
    table_base: *mut c_void,
    variant_payload: *mut c_void,
) {
    CONSOLE_TABLE_REGISTRATION_SHIM_INVOCATIONS.fetch_add(1, Ordering::Relaxed);
    let call_through = CONSOLE_TABLE_REGISTRATION_CALL_THROUGH.load(Ordering::Acquire);
    if call_through != 0 {
        unsafe {
            call_console_table_original(call_through, console_context, table_base, variant_payload);
        }
    }
}

pub fn runtime_abi_version() -> u32 {
    ABI_VERSION
}

pub fn runtime_target_triple() -> &'static str {
    "x86_64-apple-darwin"
}

pub fn runtime_name() -> &'static str {
    "m2tweop-macos"
}

pub fn injection_target_arch() -> ProcessArchitecture {
    ProcessArchitecture::X86_64
}

pub fn feral_resolved_noop_shim_targets() -> Vec<FeralNoopShimTarget> {
    // Source basis: Rust `extern "C"` functions have stable C ABI entrypoints
    // in this dylib, and `#[no_mangle]` keeps the symbol names inspectable by
    // `nm`. These addresses are only used for guarded patch previews until a
    // real call-through shim is proven.
    vec![
        FeralNoopShimTarget {
            helper_kind: FeralHelperSignatureKind::CommandRegistration,
            shim_vmaddr: noop_command_registration_shim_vmaddr(),
        },
        FeralNoopShimTarget {
            helper_kind: FeralHelperSignatureKind::ConsoleTableRegistration,
            shim_vmaddr: noop_console_table_registration_shim_vmaddr(),
        },
    ]
}

fn noop_command_registration_shim_vmaddr() -> u64 {
    symbol_vmaddr(m2tweop_macos_noop_command_registration_shim as *const ())
}

fn noop_console_table_registration_shim_vmaddr() -> u64 {
    symbol_vmaddr(m2tweop_macos_noop_console_table_registration_shim as *const ())
}

fn symbol_vmaddr(symbol: *const ()) -> u64 {
    symbol as usize as u64
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookAnchor {
    pub name: &'static str,
    pub present: bool,
    pub file_offset: Option<usize>,
    pub unslid_vmaddr: Option<u64>,
    pub rip_relative_xrefs: Vec<RipRelativeXref>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RipRelativeXref {
    pub source_section: String,
    pub displacement_file_offset: usize,
    pub displacement_vmaddr: u64,
    pub instruction: Option<RipRelativeInstruction>,
    pub nearby_relative_calls: Vec<RelativeCall>,
    pub function_start_vmaddr: Option<u64>,
    pub next_function_start_vmaddr: Option<u64>,
    pub offset_from_function_start: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelativeCall {
    pub call_file_offset: usize,
    pub call_vmaddr: u64,
    pub target_vmaddr: u64,
    pub target_function_start_vmaddr: Option<u64>,
    pub target_next_function_start_vmaddr: Option<u64>,
    pub offset_from_xref_instruction_start: Option<u64>,
    pub direct_argument_xrefs: Vec<CallArgumentXref>,
    pub argument_setups: Vec<CallArgumentSetup>,
    pub staged_string_xrefs: Vec<StagedCallStringXref>,
    pub table_entry_candidate: Option<CallTableEntryCandidate>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallArgumentXref {
    pub argument_index: usize,
    pub register: String,
    pub source_section: String,
    pub displacement_file_offset: usize,
    pub displacement_vmaddr: u64,
    pub instruction: Option<RipRelativeInstruction>,
    pub target_file_offset: usize,
    pub target_vmaddr: u64,
    pub target_section: String,
    pub target_preview: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallArgumentSetup {
    pub argument_index: usize,
    pub register: String,
    pub source_kind: CallArgumentSetupKind,
    pub source_register: Option<String>,
    pub source_section: String,
    pub instruction_file_offset: usize,
    pub instruction_vmaddr: u64,
    pub opcode_bytes: Vec<u8>,
    pub target_file_offset: Option<usize>,
    pub target_vmaddr: Option<u64>,
    pub target_section: Option<String>,
    pub target_preview: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallArgumentSetupKind {
    RipRelativeAddress,
    RegisterMove,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralNativeHookPlan {
    pub status: FeralNativeHookPlanStatus,
    pub helper_signatures: Vec<FeralHelperSignature>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralDryRunPatchPlan {
    pub status: FeralDryRunPatchPlanStatus,
    pub function_patches: Vec<FeralFunctionPatchPlan>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralDryRunPatchPlanStatus {
    IncompleteHookPlan,
    ReadyForDryRunOnly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralFunctionPatchPlan {
    pub target_vmaddr: u64,
    pub helper_kind: FeralHelperSignatureKind,
    pub function_file_offset: usize,
    pub overwrite_len: usize,
    pub relocated_instruction_count: usize,
    pub patch_encoding: FeralPatchEncoding,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralPatchEncoding {
    X86_64AbsoluteJump12,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralInlinePatchProtectionPlan {
    pub status: FeralInlinePatchProtectionPlanStatus,
    pub function_targets: Vec<FeralFunctionPatchProtection>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralInlinePatchProtectionPlanStatus {
    IncompletePatchPlan,
    InlinePatchDeniedBySegmentMaxProtection,
    ReadyForInlinePatch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralFunctionPatchProtection {
    pub target_vmaddr: u64,
    pub helper_kind: FeralHelperSignatureKind,
    pub segment_name: Option<String>,
    pub segment_max_protection: Option<i32>,
    pub segment_initial_protection: Option<i32>,
    pub status: FeralFunctionPatchProtectionStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralFunctionPatchProtectionStatus {
    WritableMaxProtection,
    WriteDeniedBySegmentMaxProtection,
    MissingSegment,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralNativeCommandCatalog {
    pub status: FeralNativeCommandCatalogStatus,
    pub script_commands: Vec<FeralScriptCommandRegistration>,
    pub console_commands: Vec<FeralConsoleCommandTableEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralNativeCommandCatalogStatus {
    IncompleteHookPlan,
    ReadyForStaticDispatchPlanning,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralScriptCommandRegistration {
    pub command_name: String,
    pub helper_target_vmaddr: u64,
    pub call_site_vmaddr: u64,
    pub registration_context_vmaddr: Option<u64>,
    pub handler_vmaddr: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralConsoleCommandTableEntry {
    pub command_name: String,
    pub description: Option<String>,
    pub helper_target_vmaddr: u64,
    pub call_site_vmaddr: u64,
    pub table_base_vmaddr: u64,
    pub table_section: String,
    pub name_field_offset: Option<u64>,
    pub description_field_offset: Option<u64>,
    pub immediate_fields: Vec<TableImmediateField>,
    pub register_fields: Vec<TableRegisterField>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralCatalogDataSeamPlan {
    pub status: FeralCatalogDataSeamPlanStatus,
    pub targets: Vec<FeralCatalogDataSeamTarget>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralCatalogDataSeamPlanStatus {
    IncompleteCatalog,
    DataSeamDeniedBySegmentProtection,
    ReadyForLiveDataSeamValidation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralCatalogDataSeamTarget {
    pub command_name: String,
    pub kind: FeralCatalogDataSeamTargetKind,
    pub static_vmaddr: u64,
    pub segment_name: Option<String>,
    pub segment_max_protection: Option<i32>,
    pub segment_initial_protection: Option<i32>,
    pub status: FeralCatalogDataSeamTargetStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FeralCatalogDataSeamTargetKind {
    ScriptRegistrationContext,
    ConsoleTableBase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralCatalogDataSeamTargetStatus {
    WritableDataSegment,
    WriteDeniedBySegmentMaxProtection,
    NotDataSegment,
    MissingSegment,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralRuntimeCatalogDataSeamPlan {
    pub status: FeralRuntimeCatalogDataSeamStatus,
    pub image_vmaddr_slide: i64,
    pub target_mappings: Vec<FeralRuntimeCatalogDataSeamTargetMapping>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralRuntimeCatalogDataSeamStatus {
    IncompleteStaticDataSeamPlan,
    InvalidImageSlide,
    MissingLiveBytes,
    ReadyForGuardedDataSeamValidation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralRuntimeCatalogDataSeamTargetMapping {
    pub status: FeralRuntimeCatalogDataSeamTargetStatus,
    pub command_name: String,
    pub kind: FeralCatalogDataSeamTargetKind,
    pub static_vmaddr: u64,
    pub runtime_vmaddr: u64,
    pub read_len: usize,
    pub observed_live_bytes: Vec<u8>,
    pub static_segment_name: Option<String>,
    pub static_segment_max_protection: Option<i32>,
    pub static_segment_initial_protection: Option<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralRuntimeCatalogDataSeamTargetStatus {
    Ready,
    MissingLiveBytes,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralDataSeamGuardedWritePlan {
    pub status: FeralDataSeamGuardedWritePlanStatus,
    pub targets: Vec<FeralDataSeamGuardedWriteTarget>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralDataSeamGuardedWritePlanStatus {
    RuntimeDataSeamNotReady,
    NoTargetsSelected,
    ReadyForGuardedNoopWrite,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralDataSeamGuardedWriteTarget {
    pub command_name: String,
    pub kind: FeralCatalogDataSeamTargetKind,
    pub static_vmaddr: u64,
    pub runtime_vmaddr: u64,
    pub write_len: usize,
    pub restore_bytes: Vec<u8>,
    pub probe_bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralDataSeamGuardedWriteReport {
    pub status: FeralDataSeamGuardedWriteReportStatus,
    pub targets_written: usize,
    pub targets_restored: usize,
    pub target_reports: Vec<FeralDataSeamGuardedWriteTargetReport>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralDataSeamGuardedWriteReportStatus {
    Restored,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralDataSeamGuardedWriteTargetReport {
    pub command_name: String,
    pub kind: FeralCatalogDataSeamTargetKind,
    pub static_vmaddr: u64,
    pub runtime_vmaddr: u64,
    pub write_len: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralDispatchDataLayoutPlan {
    pub status: FeralDispatchDataLayoutPlanStatus,
    pub source_contracts: Vec<FeralEopNativeCallContract>,
    pub script_commands: Vec<FeralScriptCommandDispatchLayout>,
    pub console_commands: Vec<FeralConsoleCommandDispatchLayout>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralDispatchDataLayoutPlanStatus {
    IncompleteCatalog,
    NoDispatchLayouts,
    PartialDispatchLayouts,
    ReadyForBackendRoutingDesign,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralEopNativeCallContract {
    pub lua_path: &'static str,
    pub backend_method: &'static str,
    pub native_entrypoint_kind: FeralNativeEntrypointKind,
    pub upstream_source: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralNativeEntrypointKind {
    ScriptCommand,
    ConsoleCommand,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralScriptCommandDispatchLayout {
    pub status: FeralScriptCommandDispatchLayoutStatus,
    pub command_name: String,
    pub helper_target_vmaddr: u64,
    pub call_site_vmaddr: u64,
    pub registration_context_vmaddr: Option<u64>,
    pub registration_context_segment: Option<String>,
    pub registration_context_writable: bool,
    pub handler_vmaddr: u64,
    pub source_contract_lua_paths: Vec<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralScriptCommandDispatchLayoutStatus {
    MissingRegistrationContext,
    DataSeamNotWritable,
    ReadyForBackendRoutingDesign,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralConsoleCommandDispatchLayout {
    pub status: FeralConsoleCommandDispatchLayoutStatus,
    pub command_name: String,
    pub description: Option<String>,
    pub helper_target_vmaddr: u64,
    pub call_site_vmaddr: u64,
    pub table_base_vmaddr: u64,
    pub table_section: String,
    pub table_base_writable: bool,
    pub name_field_offset: Option<u64>,
    pub description_field_offset: Option<u64>,
    pub immediate_field_offsets: Vec<u64>,
    pub register_field_offsets: Vec<u64>,
    pub source_contract_lua_paths: Vec<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralConsoleCommandDispatchLayoutStatus {
    MissingNameField,
    DataSeamNotWritable,
    ReadyForBackendRoutingDesign,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralNativeApiDispatchRoute {
    pub status: FeralNativeApiDispatchRouteStatus,
    pub lua_path: String,
    pub command_name: String,
    pub native_entrypoint_kind: Option<FeralNativeEntrypointKind>,
    pub source_upstream: Option<&'static str>,
    pub static_data_vmaddr: Option<u64>,
    pub handler_vmaddr: Option<u64>,
    pub helper_target_vmaddr: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralNativeApiDispatchRouteStatus {
    LayoutPlanNotReady,
    UnsupportedLuaPath,
    UnknownCommand,
    CommandLayoutNotReady,
    ReadyForGuardedBackendDispatch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralRuntimeNativeApiDispatchRoute {
    pub status: FeralRuntimeNativeApiDispatchRouteStatus,
    pub lua_path: String,
    pub command_name: String,
    pub native_entrypoint_kind: Option<FeralNativeEntrypointKind>,
    pub source_upstream: Option<&'static str>,
    pub static_data_vmaddr: Option<u64>,
    pub runtime_data_vmaddr: Option<u64>,
    pub handler_runtime_vmaddr: Option<u64>,
    pub helper_runtime_vmaddr: Option<u64>,
    pub observed_data_bytes: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralRuntimeNativeApiDispatchRouteStatus {
    StaticRouteNotReady,
    RuntimeDataSeamNotReady,
    InvalidImageSlide,
    RuntimeDataSeamMissing,
    ReadyForGuardedBackendDispatch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralConsoleCommandCallPlan {
    pub status: FeralConsoleCommandCallPlanStatus,
    pub command_name: String,
    pub args: String,
    pub runtime_table_base_vmaddr: Option<u64>,
    pub helper_runtime_vmaddr: Option<u64>,
    pub error_buffer_len: usize,
    pub fallback_error: &'static str,
    pub source_upstream: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralConsoleCommandCallPlanStatus {
    RuntimeRouteNotReady,
    UnsupportedNativeEntrypoint,
    ReadyForGuardedExecutor,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralConsoleCommandCallReport {
    pub status: FeralConsoleCommandCallReportStatus,
    pub command_name: String,
    pub args: String,
    pub native_returned: bool,
    pub error_string: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralConsoleCommandCallReportStatus {
    ReturnedErrorBuffer,
    ReturnedFallbackError,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeralConsoleCommandCallError {
    PlanNotReady {
        status: FeralConsoleCommandCallPlanStatus,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralScriptCommandCallPlan {
    pub status: FeralScriptCommandCallPlanStatus,
    pub command_name: String,
    pub args: String,
    pub full_command: String,
    pub fake_text_start_offset: usize,
    pub runtime_registration_context_vmaddr: Option<u64>,
    pub handler_runtime_vmaddr: Option<u64>,
    pub helper_runtime_vmaddr: Option<u64>,
    pub source_upstream: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralScriptCommandCallPlanStatus {
    RuntimeRouteNotReady,
    UnsupportedNativeEntrypoint,
    ReadyForGuardedExecutor,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralScriptCommandCallReport {
    pub status: FeralScriptCommandCallReportStatus,
    pub command_name: String,
    pub args: String,
    pub full_command: String,
    pub fake_text_start_offset: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralScriptCommandCallReportStatus {
    NativeExecuted,
    NativeReturnedFalse,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeralScriptCommandCallError {
    PlanNotReady {
        status: FeralScriptCommandCallPlanStatus,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralNativeCallAbiPlan {
    pub status: FeralNativeCallAbiPlanStatus,
    pub script_handlers: Vec<FeralScriptCommandHandlerAbi>,
    pub console_dispatcher: FeralConsoleDispatcherAbi,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralNativeCallAbiPlanStatus {
    LayoutPlanNotReady,
    NoScriptHandlers,
    PartialAbiEvidence,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralScriptCommandHandlerAbi {
    pub status: FeralScriptCommandHandlerAbiStatus,
    pub command_name: String,
    pub handler_vmaddr: u64,
    pub function_file_offset: Option<usize>,
    pub function_scan_len: Option<usize>,
    pub parser_argument_register: Option<String>,
    pub parser_argument_saved_register: Option<String>,
    pub relative_call_count: usize,
    pub source_contract_lua_paths: Vec<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralScriptCommandHandlerAbiStatus {
    DispatchLayoutNotReady,
    MissingHandlerBody,
    MissingParserArgumentEvidence,
    MissingNativeCallEvidence,
    ReadyForGuardedParserExecutorDesign,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralConsoleDispatcherAbi {
    pub status: FeralConsoleDispatcherAbiStatus,
    pub registration_helper_vmaddr: Option<u64>,
    pub registration_helper_argument_reads: usize,
    pub registration_helper_relative_call_count: usize,
    pub evidence: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralConsoleDispatcherAbiStatus {
    MissingConsoleLayout,
    MissingRegistrationHelperEvidence,
    RegistrationHelperOnlyDispatcherUnresolved,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralScriptCommandObjectFactoryAbi {
    pub status: FeralScriptCommandObjectFactoryAbiStatus,
    pub command_name: String,
    pub handler_vmaddr: Option<u64>,
    pub allocation_size_bytes: Option<u32>,
    pub allocation_helper_vmaddr: Option<u64>,
    pub object_register: Option<String>,
    pub constructor_helper_vmaddr: Option<u64>,
    pub vtable_field_offset: Option<i32>,
    pub parsed_value_field_offset: Option<i32>,
    pub return_register: Option<String>,
    pub source_contract_lua_paths: Vec<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralScriptCommandObjectFactoryAbiStatus {
    UnknownCommand,
    NativeCallAbiNotReady,
    MissingHandlerBody,
    MissingAllocationEvidence,
    MissingAllocationHelperEvidence,
    MissingObjectRegisterEvidence,
    MissingConstructorCallEvidence,
    MissingVtableWriteEvidence,
    MissingParsedValueWriteEvidence,
    MissingReturnObjectEvidence,
    ReadyForGuardedObjectFactoryDesign,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralScriptParserInputAbi {
    pub status: FeralScriptParserInputAbiStatus,
    pub command_name: String,
    pub projected_size_bytes: usize,
    pub text_buffer_offset: usize,
    pub byte_size_offset: usize,
    pub end_string_offset: usize,
    pub unicode_pointer_pointer_offset: usize,
    pub current_read_offset: usize,
    pub current_line_offset: usize,
    pub line_number_offset: usize,
    pub class_pointer_offset: usize,
    pub observed_access_offsets: Vec<i32>,
    pub unresolved_runtime_fields: Vec<&'static str>,
    pub source_upstream: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralScriptParserInputAbiStatus {
    ObjectFactoryAbiNotReady,
    MissingRequiredParserAccessEvidence,
    ReadyForGuardedParserInputLayoutDesign,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralScriptCommandRegistryAbiPlan {
    pub status: FeralScriptCommandRegistryAbiStatus,
    pub command_name: String,
    pub helper_target_vmaddr: Option<u64>,
    pub global_registry_pointer_vmaddr: Option<u64>,
    pub registry_header_allocation_size: Option<u32>,
    pub registry_entries_allocation_size: Option<u32>,
    pub initial_entry_capacity: Option<usize>,
    pub entry_stride_bytes: Option<usize>,
    pub registration_insert_helper_vmaddr: Option<u64>,
    pub registration_context_vmaddr: Option<u64>,
    pub handler_factory_vmaddr: Option<u64>,
    pub parser_class_pointer_offset: usize,
    pub unresolved_live_requirements: Vec<&'static str>,
    pub source_upstream: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralScriptCommandRegistryAbiStatus {
    ParserInputAbiNotReady,
    MissingCommandLayout,
    MissingRegistrationHelperBody,
    MissingGlobalRegistryPointerEvidence,
    MissingRegistryAllocationEvidence,
    MissingRegistrationInsertHelperEvidence,
    ReadyForLiveRegistryLookupDesign,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralRuntimeScriptCommandRegistryPlan {
    pub status: FeralRuntimeScriptCommandRegistryStatus,
    pub command_name: String,
    pub image_vmaddr_slide: i64,
    pub static_global_registry_pointer_vmaddr: Option<u64>,
    pub runtime_global_registry_pointer_vmaddr: Option<u64>,
    pub observed_live_registry_vmaddr: Option<u64>,
    pub runtime_registration_context_vmaddr: Option<u64>,
    pub runtime_handler_factory_vmaddr: Option<u64>,
    pub parser_class_pointer_offset: usize,
    pub unresolved_live_requirements: Vec<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralRuntimeScriptCommandRegistryStatus {
    StaticRegistryAbiNotReady,
    InvalidImageSlide,
    MissingLiveGlobalRegistryPointerBytes,
    EmptyLiveGlobalRegistryPointer,
    ReadyForGuardedRegistryLookup,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralRuntimeScriptCommandRegistryLookupPlan {
    pub status: FeralRuntimeScriptCommandRegistryLookupStatus,
    pub command_name: String,
    pub live_registry_vmaddr: Option<u64>,
    pub runtime_entries_vmaddr: Option<u64>,
    pub registry_capacity: Option<usize>,
    pub entry_stride_bytes: usize,
    pub matched_entry_index: Option<usize>,
    pub runtime_entry_vmaddr: Option<u64>,
    pub runtime_script_class_vmaddr: Option<u64>,
    pub observed_class_pointer_vmaddr: Option<u64>,
    pub observed_handler_factory_vmaddr: Option<u64>,
    pub expected_class_pointer_vmaddr: Option<u64>,
    pub expected_handler_factory_vmaddr: Option<u64>,
    pub parser_class_pointer_offset: usize,
    pub unresolved_live_requirements: Vec<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralRuntimeScriptCommandRegistryLookupStatus {
    RuntimeRegistryPlanNotReady,
    MissingRegistryHeaderBytes,
    InvalidRegistryCapacity,
    MissingRegistryEntriesPointer,
    MissingRegistryEntryBytes,
    MissingCommandNameBytes,
    CommandNotFound,
    EmptyClassPointer,
    EmptyHandlerFactory,
    MissingRegistrationContextClassPointerBytes,
    EmptyRegistrationContextClassPointer,
    ClassPointerMismatch,
    HandlerFactoryMismatch,
    ReadyForParserClassPointer,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralScriptParserInputConstructionPlan {
    pub status: FeralScriptParserInputConstructionStatus,
    pub command_name: String,
    pub args: String,
    pub full_command: String,
    pub full_command_nul_bytes: Vec<u8>,
    pub parser_input_bytes: Vec<u8>,
    pub projected_size_bytes: usize,
    pub text_buffer_vmaddr: Option<u64>,
    pub end_string_vmaddr: Option<u64>,
    pub unicode_pointer_pointer_vmaddr: Option<u64>,
    pub class_pointer_vmaddr: Option<u64>,
    pub script_class_vmaddr: Option<u64>,
    pub handler_factory_vmaddr: Option<u64>,
    pub fake_text_start_offset: usize,
    pub parser_class_pointer_offset: usize,
    pub source_upstream: &'static str,
    pub unresolved_live_requirements: Vec<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralScriptParserInputConstructionStatus {
    ParserInputAbiNotReady,
    ScriptCommandCallPlanNotReady,
    RegistryLookupNotReady,
    UnicodeStringConstructionNotReady,
    MissingTextBufferAddress,
    MissingUnicodePointerPointerAddress,
    InvalidTextBufferRange,
    ReadyForGuardedParserAllocation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralScriptParserPathAbi {
    pub status: FeralScriptParserPathAbiStatus,
    pub command_name: String,
    pub constructor_helper_vmaddr: Option<u64>,
    pub script_path_helper_vmaddr: Option<u64>,
    pub object_path_assign_helper_vmaddr: Option<u64>,
    pub unicode_pointer_pointer_offset: usize,
    pub object_script_path_field_offset: Option<usize>,
    pub source_upstream: &'static str,
    pub unresolved_live_requirements: Vec<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralScriptParserPathAbiStatus {
    ObjectFactoryAbiNotReady,
    MissingConstructorHelperBody,
    MissingScriptPathHelperEvidence,
    MissingObjectPathAssignHelperEvidence,
    ReadyForGuardedUnicodePathDesign,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralScriptParserUnicodeStringAbi {
    pub status: FeralScriptParserUnicodeStringAbiStatus,
    pub command_name: String,
    pub script_path_helper_vmaddr: Option<u64>,
    pub unicode_pointer_pointer_offset: usize,
    pub length_helper_vmaddr: Option<u64>,
    pub buffer_helper_vmaddr: Option<u64>,
    pub path_helper_relative_call_count: usize,
    pub source_upstream: &'static str,
    pub unresolved_live_requirements: Vec<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralScriptParserUnicodeStringAbiStatus {
    ParserPathAbiNotReady,
    MissingScriptPathHelperBody,
    MissingLengthHelperEvidence,
    MissingBufferHelperEvidence,
    ReadyForGuardedUnicodeStringReaderDesign,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralScriptParserUnicodeStringConstructionPlan {
    pub status: FeralScriptParserUnicodeStringConstructionStatus,
    pub command_name: String,
    pub path: String,
    pub unicode_pointer_pointer_vmaddr: Option<u64>,
    pub unicode_string_object_vmaddr: Option<u64>,
    pub pointer_pointer_bytes: Vec<u8>,
    pub unicode_string_object_bytes: Vec<u8>,
    pub allocation_size_bytes: usize,
    pub length_code_units: usize,
    pub refcount_offset: usize,
    pub length_offset: usize,
    pub capacity_offset: usize,
    pub buffer_offset: usize,
    pub source_upstream: &'static str,
    pub unresolved_live_requirements: Vec<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralScriptParserUnicodeStringConstructionStatus {
    UnicodeStringAbiNotReady,
    MissingPointerPointerAddress,
    MissingStringObjectAddress,
    StringTooLong,
    ReadyForGuardedUnicodeStringAllocation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralScriptCommandInvocationAllocationPlan {
    pub status: FeralScriptCommandInvocationAllocationStatus,
    pub command_name: String,
    pub args: String,
    pub full_command: String,
    pub allocation_base_vmaddr: Option<u64>,
    pub total_allocation_bytes: Option<usize>,
    pub text_buffer_vmaddr: Option<u64>,
    pub unicode_pointer_pointer_vmaddr: Option<u64>,
    pub unicode_string_object_vmaddr: Option<u64>,
    pub parser_input_vmaddr: Option<u64>,
    pub end_string_vmaddr: Option<u64>,
    pub class_pointer_vmaddr: Option<u64>,
    pub script_class_vmaddr: Option<u64>,
    pub handler_factory_vmaddr: Option<u64>,
    pub unicode_string_status: Option<FeralScriptParserUnicodeStringConstructionStatus>,
    pub parser_input_status: Option<FeralScriptParserInputConstructionStatus>,
    pub allocations: Vec<FeralScriptCommandInvocationAllocation>,
    pub source_upstream: &'static str,
    pub unresolved_live_requirements: Vec<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralScriptCommandInvocationAllocationStatus {
    ScriptCommandCallPlanNotReady,
    MissingAllocationBaseAddress,
    InvalidAllocationRange,
    UnicodeStringConstructionNotReady,
    ParserInputConstructionNotReady,
    ReadyForGuardedInvocationAllocation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralScriptCommandInvocationAllocation {
    pub kind: FeralScriptCommandInvocationAllocationKind,
    pub runtime_vmaddr: u64,
    pub bytes: Vec<u8>,
    pub source_upstream: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralScriptCommandInvocationAllocationKind {
    TextBuffer,
    UnicodePointerPointer,
    UnicodeStringObject,
    ParserInput,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralScriptCommandInvocationAllocationReport {
    pub status: FeralScriptCommandInvocationAllocationReportStatus,
    pub command_name: String,
    pub allocations_written: usize,
    pub total_written_bytes: usize,
    pub parser_input_vmaddr: Option<u64>,
    pub handler_factory_vmaddr: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralScriptCommandInvocationAllocationReportStatus {
    CopiedAndVerified,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeralScriptCommandInvocationAllocationError {
    PlanNotReady {
        status: FeralScriptCommandInvocationAllocationStatus,
    },
    WriteFailed {
        kind: FeralScriptCommandInvocationAllocationKind,
        runtime_vmaddr: u64,
        len: usize,
    },
    VerifyMissingBytes {
        kind: FeralScriptCommandInvocationAllocationKind,
        runtime_vmaddr: u64,
        len: usize,
    },
    VerifyFailed {
        kind: FeralScriptCommandInvocationAllocationKind,
        runtime_vmaddr: u64,
        expected_bytes: Vec<u8>,
        observed_bytes: Vec<u8>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralScriptCommandInvocationMemoryReservationPlan {
    pub status: FeralScriptCommandInvocationMemoryReservationStatus,
    pub command_name: String,
    pub image_vmaddr_slide: i64,
    pub static_allocation_helper_vmaddr: Option<u64>,
    pub runtime_allocation_helper_vmaddr: Option<u64>,
    pub allocation_size_bytes: Option<usize>,
    pub source_upstream: &'static str,
    pub unresolved_live_requirements: Vec<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralScriptCommandInvocationMemoryReservationStatus {
    ObjectFactoryAbiNotReady,
    MissingAllocationHelper,
    MissingAllocationSize,
    InvalidImageSlide,
    ReadyForGuardedAllocationHelperCall,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralScriptCommandInvocationMemoryReservationReport {
    pub status: FeralScriptCommandInvocationMemoryReservationReportStatus,
    pub command_name: String,
    pub runtime_allocation_helper_vmaddr: u64,
    pub allocation_size_bytes: usize,
    pub allocation_base_vmaddr: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralScriptCommandInvocationMemoryReservationReportStatus {
    ReservedBaseAddress,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeralScriptCommandInvocationMemoryReservationError {
    PlanNotReady {
        status: FeralScriptCommandInvocationMemoryReservationStatus,
    },
    AllocatorReturnedNull {
        allocator_vmaddr: u64,
        allocation_size_bytes: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralScriptCommandNativeCallKind {
    AllocationHelper,
    ObjectFactory,
    ObjectMethod,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeralScriptCommandNativeCallError {
    NullFunctionAddress {
        kind: FeralScriptCommandNativeCallKind,
    },
    FunctionAddressOutOfRange {
        kind: FeralScriptCommandNativeCallKind,
        vmaddr: u64,
    },
    MissingObjectVtableBytes {
        object_vmaddr: u64,
    },
    ObjectVtableNull {
        object_vmaddr: u64,
    },
    MissingMethodPointerBytes {
        object_vmaddr: u64,
        vtable_vmaddr: u64,
    },
    MethodPointerNull {
        object_vmaddr: u64,
        vtable_vmaddr: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralScriptCommandObjectFactoryInvocationPlan {
    pub status: FeralScriptCommandObjectFactoryInvocationStatus,
    pub command_name: String,
    pub parser_input_vmaddr: Option<u64>,
    pub handler_factory_vmaddr: Option<u64>,
    pub script_class_vmaddr: Option<u64>,
    pub object_vmaddr: Option<u64>,
    pub source_upstream: &'static str,
    pub unresolved_live_requirements: Vec<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralScriptCommandObjectFactoryInvocationStatus {
    AllocationPlanNotReady,
    AllocationReportMismatch,
    MissingParserInputAddress,
    MissingHandlerFactoryAddress,
    ReadyForGuardedObjectFactoryCall,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralScriptCommandObjectFactoryInvocationReport {
    pub status: FeralScriptCommandObjectFactoryInvocationReportStatus,
    pub command_name: String,
    pub parser_input_vmaddr: u64,
    pub handler_factory_vmaddr: u64,
    pub object_vmaddr: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralScriptCommandObjectFactoryInvocationReportStatus {
    ObjectCreated,
    FactoryReturnedNull,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeralScriptCommandObjectFactoryInvocationError {
    PlanNotReady {
        status: FeralScriptCommandObjectFactoryInvocationStatus,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralScriptCommandObjectMethodInvocationPlan {
    pub status: FeralScriptCommandObjectMethodInvocationStatus,
    pub command_name: String,
    pub object_vmaddr: Option<u64>,
    pub source_upstream: &'static str,
    pub unresolved_live_requirements: Vec<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralScriptCommandObjectMethodInvocationStatus {
    FactoryPlanNotReady,
    FactoryReportMismatch,
    FactoryReportNoObject,
    MissingObjectAddress,
    ReadyForGuardedObjectMethodCall,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralScriptCommandObjectMethodInvocationReport {
    pub status: FeralScriptCommandObjectMethodInvocationReportStatus,
    pub command_name: String,
    pub object_vmaddr: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralScriptCommandObjectMethodInvocationReportStatus {
    NativeMethodInvoked,
    NativeMethodReturnedFalse,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeralScriptCommandObjectMethodInvocationError {
    PlanNotReady {
        status: FeralScriptCommandObjectMethodInvocationStatus,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralScriptCommandGuardedInvocationReport {
    pub status: FeralScriptCommandGuardedInvocationReportStatus,
    pub command_name: String,
    pub allocations_written: usize,
    pub total_written_bytes: usize,
    pub object_vmaddr: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralScriptCommandGuardedInvocationReportStatus {
    ObjectMethodInvoked,
    ObjectMethodReturnedFalse,
    FactoryReturnedNull,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeralScriptCommandGuardedInvocationError {
    Reservation(FeralScriptCommandInvocationMemoryReservationError),
    Allocation(FeralScriptCommandInvocationAllocationError),
    Factory(FeralScriptCommandObjectFactoryInvocationError),
    Method(FeralScriptCommandObjectMethodInvocationError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralScriptCommandCurrentProcessReadinessPlan {
    pub status: FeralScriptCommandCurrentProcessReadinessStatus,
    pub command_name: String,
    pub full_command: String,
    pub image_vmaddr_slide: i64,
    pub object_factory_abi_status: FeralScriptCommandObjectFactoryAbiStatus,
    pub call_plan_status: FeralScriptCommandCallPlanStatus,
    pub parser_abi_status: FeralScriptParserInputAbiStatus,
    pub string_abi_status: FeralScriptParserUnicodeStringAbiStatus,
    pub runtime_registry_status: Option<FeralRuntimeScriptCommandRegistryStatus>,
    pub registry_lookup_status: Option<FeralRuntimeScriptCommandRegistryLookupStatus>,
    pub reservation_status: Option<FeralScriptCommandInvocationMemoryReservationStatus>,
    pub sizing_allocation_status: Option<FeralScriptCommandInvocationAllocationStatus>,
    pub live_registry_vmaddr: Option<u64>,
    pub runtime_script_class_vmaddr: Option<u64>,
    pub class_pointer_vmaddr: Option<u64>,
    pub parser_class_pointer_offset: usize,
    pub handler_factory_vmaddr: Option<u64>,
    pub runtime_allocation_helper_vmaddr: Option<u64>,
    pub allocation_size_bytes: Option<usize>,
    pub source_upstream: &'static str,
    pub unresolved_live_requirements: Vec<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralScriptCommandCurrentProcessInvocationPlan {
    pub readiness: FeralScriptCommandCurrentProcessReadinessPlan,
    pub object_abi: FeralScriptCommandObjectFactoryAbi,
    pub call_plan: FeralScriptCommandCallPlan,
    pub parser_abi: FeralScriptParserInputAbi,
    pub string_abi: FeralScriptParserUnicodeStringAbi,
    pub registry_lookup: Option<FeralRuntimeScriptCommandRegistryLookupPlan>,
    pub sizing_allocation: Option<FeralScriptCommandInvocationAllocationPlan>,
    pub reservation: Option<FeralScriptCommandInvocationMemoryReservationPlan>,
    pub source_upstream: &'static str,
    pub unresolved_live_requirements: Vec<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralScriptCommandCurrentProcessReadinessStatus {
    ObjectFactoryAbiNotReady,
    ScriptCommandCallPlanNotReady,
    ParserInputAbiNotReady,
    UnicodeStringAbiNotReady,
    RuntimeRegistryPlanNotReady,
    RegistryLookupNotReady,
    InvocationSizingNotReady,
    ReservationPlanNotReady,
    InvocationPlanMismatch,
    ReadyForCurrentProcessGuardedInvocation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralScriptCommandReadinessPollAttempt {
    pub attempt: usize,
    pub readiness: FeralScriptCommandCurrentProcessReadinessPlan,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralScriptCommandReadinessPollReport {
    pub status: FeralScriptCommandReadinessPollStatus,
    pub requested_attempts: usize,
    pub attempts: Vec<FeralScriptCommandReadinessPollAttempt>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralScriptCommandReadinessPollStatus {
    Ready,
    TimedOut,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeralScriptCommandCurrentProcessInvocationError {
    Readiness(FeralScriptCommandCurrentProcessReadinessStatus),
    NativeCall(FeralScriptCommandNativeCallError),
    Guarded(FeralScriptCommandGuardedInvocationError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralScriptCommandDispatchContract {
    CurrentThreadDiagnosticOnly,
    GameThreadDispatchProven,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralScriptCommandCleanupContract {
    UpstreamSharedPtrDropOnly,
    SourceFaithfulReleaseProven,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralScriptCommandInvocationExecutionMode {
    DiagnosticOneShot,
    PlayableBackend,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralScriptCommandInvocationExecutionDecisionStatus {
    ReadyForOneShotDiagnostic,
    RepeatedDiagnosticRefused,
    GameThreadDispatchUnproven,
    SourceFaithfulCleanupUnproven,
    ReadyForPlayableBackend,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralScriptCommandInvocationExecutionDecision {
    pub status: FeralScriptCommandInvocationExecutionDecisionStatus,
    pub native_call_allowed: bool,
    pub unresolved_live_requirements: Vec<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralScriptCommandInvocationExecutionPolicy {
    pub mode: FeralScriptCommandInvocationExecutionMode,
    pub dispatch_contract: FeralScriptCommandDispatchContract,
    pub cleanup_contract: FeralScriptCommandCleanupContract,
    pub successful_invocations: usize,
}

impl FeralScriptCommandInvocationExecutionPolicy {
    pub fn one_shot_diagnostic() -> Self {
        Self {
            mode: FeralScriptCommandInvocationExecutionMode::DiagnosticOneShot,
            dispatch_contract: FeralScriptCommandDispatchContract::CurrentThreadDiagnosticOnly,
            cleanup_contract: FeralScriptCommandCleanupContract::UpstreamSharedPtrDropOnly,
            successful_invocations: 0,
        }
    }

    pub fn playable_backend(
        dispatch_contract: FeralScriptCommandDispatchContract,
        cleanup_contract: FeralScriptCommandCleanupContract,
    ) -> Self {
        Self {
            mode: FeralScriptCommandInvocationExecutionMode::PlayableBackend,
            dispatch_contract,
            cleanup_contract,
            successful_invocations: 0,
        }
    }

    pub fn evaluate(&self) -> FeralScriptCommandInvocationExecutionDecision {
        match self.mode {
            FeralScriptCommandInvocationExecutionMode::DiagnosticOneShot => {
                if self.successful_invocations == 0 {
                    FeralScriptCommandInvocationExecutionDecision {
                        status: FeralScriptCommandInvocationExecutionDecisionStatus::ReadyForOneShotDiagnostic,
                        native_call_allowed: true,
                        unresolved_live_requirements: vec![
                            "prove source-faithful object/allocation cleanup before repeated invocations",
                            "prove game-thread dispatch before exposing a playable backend",
                        ],
                    }
                } else {
                    FeralScriptCommandInvocationExecutionDecision {
                        status: FeralScriptCommandInvocationExecutionDecisionStatus::RepeatedDiagnosticRefused,
                        native_call_allowed: false,
                        unresolved_live_requirements: vec![
                            "prove source-faithful object/allocation cleanup before repeated invocations",
                        ],
                    }
                }
            }
            FeralScriptCommandInvocationExecutionMode::PlayableBackend => {
                if self.dispatch_contract
                    != FeralScriptCommandDispatchContract::GameThreadDispatchProven
                {
                    FeralScriptCommandInvocationExecutionDecision {
                        status: FeralScriptCommandInvocationExecutionDecisionStatus::GameThreadDispatchUnproven,
                        native_call_allowed: false,
                        unresolved_live_requirements: vec![
                            "dispatch script-command invocations on the source-faithful Feral/game thread",
                        ],
                    }
                } else if self.cleanup_contract
                    != FeralScriptCommandCleanupContract::SourceFaithfulReleaseProven
                {
                    FeralScriptCommandInvocationExecutionDecision {
                        status: FeralScriptCommandInvocationExecutionDecisionStatus::SourceFaithfulCleanupUnproven,
                        native_call_allowed: false,
                        unresolved_live_requirements: vec![
                            "destroy/release script objects and invocation allocations with source-faithful ownership semantics",
                        ],
                    }
                } else {
                    FeralScriptCommandInvocationExecutionDecision {
                        status: FeralScriptCommandInvocationExecutionDecisionStatus::ReadyForPlayableBackend,
                        native_call_allowed: true,
                        unresolved_live_requirements: Vec::new(),
                    }
                }
            }
        }
    }

    pub fn record_successful_invocation(&mut self) {
        self.successful_invocations = self.successful_invocations.saturating_add(1);
    }
}

#[derive(Debug, Clone, Copy)]
pub struct FeralScriptCommandReservedGuardedInvocationPlan<'a> {
    pub reservation_plan: &'a FeralScriptCommandInvocationMemoryReservationPlan,
    pub call_plan: &'a FeralScriptCommandCallPlan,
    pub parser_abi: &'a FeralScriptParserInputAbi,
    pub string_abi: &'a FeralScriptParserUnicodeStringAbi,
    pub registry_lookup: &'a FeralRuntimeScriptCommandRegistryLookupPlan,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeralDataSeamGuardedWriteError {
    PlanNotReady {
        status: FeralDataSeamGuardedWritePlanStatus,
    },
    MissingLiveBytes {
        command_name: String,
        kind: FeralCatalogDataSeamTargetKind,
        runtime_vmaddr: u64,
    },
    LiveBytesChanged {
        command_name: String,
        kind: FeralCatalogDataSeamTargetKind,
        runtime_vmaddr: u64,
        expected_bytes: Vec<u8>,
        observed_bytes: Vec<u8>,
    },
    ProbeWriteFailed {
        command_name: String,
        kind: FeralCatalogDataSeamTargetKind,
        runtime_vmaddr: u64,
    },
    ProbeVerifyFailed {
        command_name: String,
        kind: FeralCatalogDataSeamTargetKind,
        runtime_vmaddr: u64,
        expected_bytes: Vec<u8>,
        observed_bytes: Vec<u8>,
        restored: bool,
    },
    RestoreFailed {
        command_name: String,
        kind: FeralCatalogDataSeamTargetKind,
        runtime_vmaddr: u64,
    },
}

impl FeralRuntimeCatalogDataSeamPlan {
    pub fn guarded_noop_write_plan(&self, max_targets: usize) -> FeralDataSeamGuardedWritePlan {
        if self.status != FeralRuntimeCatalogDataSeamStatus::ReadyForGuardedDataSeamValidation {
            return FeralDataSeamGuardedWritePlan {
                status: FeralDataSeamGuardedWritePlanStatus::RuntimeDataSeamNotReady,
                targets: Vec::new(),
            };
        }

        let mut candidates = self
            .target_mappings
            .iter()
            .filter(|mapping| mapping.status == FeralRuntimeCatalogDataSeamTargetStatus::Ready)
            .collect::<Vec<_>>();
        candidates.sort_by(|left, right| {
            data_seam_runtime_read_len(left.kind)
                .cmp(&data_seam_runtime_read_len(right.kind))
                .then_with(|| left.command_name.cmp(&right.command_name))
                .then_with(|| format!("{:?}", left.kind).cmp(&format!("{:?}", right.kind)))
                .then_with(|| left.static_vmaddr.cmp(&right.static_vmaddr))
        });

        let targets = candidates
            .into_iter()
            .take(max_targets)
            .map(|mapping| FeralDataSeamGuardedWriteTarget {
                command_name: mapping.command_name.clone(),
                kind: mapping.kind,
                static_vmaddr: mapping.static_vmaddr,
                runtime_vmaddr: mapping.runtime_vmaddr,
                write_len: mapping.observed_live_bytes.len(),
                restore_bytes: mapping.observed_live_bytes.clone(),
                probe_bytes: mapping.observed_live_bytes.clone(),
            })
            .collect::<Vec<_>>();

        let status = if targets.is_empty() {
            FeralDataSeamGuardedWritePlanStatus::NoTargetsSelected
        } else {
            FeralDataSeamGuardedWritePlanStatus::ReadyForGuardedNoopWrite
        };

        FeralDataSeamGuardedWritePlan { status, targets }
    }
}

impl FeralDispatchDataLayoutPlan {
    pub fn route_native_api_call(
        &self,
        lua_path: &str,
        command_name: &str,
    ) -> FeralNativeApiDispatchRoute {
        if matches!(
            self.status,
            FeralDispatchDataLayoutPlanStatus::IncompleteCatalog
                | FeralDispatchDataLayoutPlanStatus::NoDispatchLayouts
        ) {
            return native_api_dispatch_route_not_ready(
                FeralNativeApiDispatchRouteStatus::LayoutPlanNotReady,
                lua_path,
                command_name,
            );
        }

        let Some(contract) = self
            .source_contracts
            .iter()
            .find(|contract| contract.lua_path == lua_path)
        else {
            return native_api_dispatch_route_not_ready(
                FeralNativeApiDispatchRouteStatus::UnsupportedLuaPath,
                lua_path,
                command_name,
            );
        };

        match contract.native_entrypoint_kind {
            FeralNativeEntrypointKind::ScriptCommand => {
                let effective_command = if lua_path == "M2TWEOP.setScriptCounter" {
                    "set_event_counter"
                } else {
                    command_name
                };
                let Some(layout) = self
                    .script_commands
                    .iter()
                    .find(|layout| layout.command_name == effective_command)
                else {
                    return native_api_dispatch_route_for_contract(
                        FeralNativeApiDispatchRouteStatus::UnknownCommand,
                        contract,
                        effective_command,
                        None,
                        None,
                        None,
                    );
                };
                let status = if layout.status
                    == FeralScriptCommandDispatchLayoutStatus::ReadyForBackendRoutingDesign
                {
                    FeralNativeApiDispatchRouteStatus::ReadyForGuardedBackendDispatch
                } else {
                    FeralNativeApiDispatchRouteStatus::CommandLayoutNotReady
                };
                native_api_dispatch_route_for_contract(
                    status,
                    contract,
                    effective_command,
                    layout.registration_context_vmaddr,
                    Some(layout.handler_vmaddr),
                    Some(layout.helper_target_vmaddr),
                )
            }
            FeralNativeEntrypointKind::ConsoleCommand => {
                let Some(layout) = self
                    .console_commands
                    .iter()
                    .find(|layout| layout.command_name == command_name)
                else {
                    return native_api_dispatch_route_for_contract(
                        FeralNativeApiDispatchRouteStatus::UnknownCommand,
                        contract,
                        command_name,
                        None,
                        None,
                        None,
                    );
                };
                let status = if layout.status
                    == FeralConsoleCommandDispatchLayoutStatus::ReadyForBackendRoutingDesign
                {
                    FeralNativeApiDispatchRouteStatus::ReadyForGuardedBackendDispatch
                } else {
                    FeralNativeApiDispatchRouteStatus::CommandLayoutNotReady
                };
                native_api_dispatch_route_for_contract(
                    status,
                    contract,
                    command_name,
                    Some(layout.table_base_vmaddr),
                    None,
                    Some(layout.helper_target_vmaddr),
                )
            }
        }
    }
}

impl FeralNativeApiDispatchRoute {
    pub fn with_runtime_data_seams(
        &self,
        runtime_data_seams: &FeralRuntimeCatalogDataSeamPlan,
    ) -> FeralRuntimeNativeApiDispatchRoute {
        if self.status != FeralNativeApiDispatchRouteStatus::ReadyForGuardedBackendDispatch {
            return runtime_native_api_dispatch_route_from_static(
                FeralRuntimeNativeApiDispatchRouteStatus::StaticRouteNotReady,
                self,
                None,
                None,
                None,
                Vec::new(),
            );
        }
        if runtime_data_seams.status == FeralRuntimeCatalogDataSeamStatus::InvalidImageSlide {
            return runtime_native_api_dispatch_route_from_static(
                FeralRuntimeNativeApiDispatchRouteStatus::InvalidImageSlide,
                self,
                None,
                None,
                None,
                Vec::new(),
            );
        }
        if !matches!(
            runtime_data_seams.status,
            FeralRuntimeCatalogDataSeamStatus::ReadyForGuardedDataSeamValidation
                | FeralRuntimeCatalogDataSeamStatus::MissingLiveBytes
        ) {
            return runtime_native_api_dispatch_route_from_static(
                FeralRuntimeNativeApiDispatchRouteStatus::RuntimeDataSeamNotReady,
                self,
                None,
                None,
                None,
                Vec::new(),
            );
        }

        let Some(static_data_vmaddr) = self.static_data_vmaddr else {
            return runtime_native_api_dispatch_route_from_static(
                FeralRuntimeNativeApiDispatchRouteStatus::RuntimeDataSeamMissing,
                self,
                None,
                None,
                None,
                Vec::new(),
            );
        };
        let Some(mapping) = runtime_data_seams
            .target_mappings
            .iter()
            .find(|mapping| mapping.static_vmaddr == static_data_vmaddr)
        else {
            return runtime_native_api_dispatch_route_from_static(
                FeralRuntimeNativeApiDispatchRouteStatus::RuntimeDataSeamMissing,
                self,
                None,
                None,
                None,
                Vec::new(),
            );
        };
        if mapping.status != FeralRuntimeCatalogDataSeamTargetStatus::Ready {
            return runtime_native_api_dispatch_route_from_static(
                FeralRuntimeNativeApiDispatchRouteStatus::RuntimeDataSeamMissing,
                self,
                Some(mapping.runtime_vmaddr),
                None,
                None,
                mapping.observed_live_bytes.clone(),
            );
        }
        let Some(helper_runtime_vmaddr) = apply_vmaddr_slide_opt(
            self.helper_target_vmaddr,
            runtime_data_seams.image_vmaddr_slide,
        ) else {
            return runtime_native_api_dispatch_route_from_static(
                FeralRuntimeNativeApiDispatchRouteStatus::InvalidImageSlide,
                self,
                Some(mapping.runtime_vmaddr),
                None,
                None,
                mapping.observed_live_bytes.clone(),
            );
        };
        let Some(handler_runtime_vmaddr) =
            apply_vmaddr_slide_opt(self.handler_vmaddr, runtime_data_seams.image_vmaddr_slide)
        else {
            return runtime_native_api_dispatch_route_from_static(
                FeralRuntimeNativeApiDispatchRouteStatus::InvalidImageSlide,
                self,
                Some(mapping.runtime_vmaddr),
                None,
                helper_runtime_vmaddr,
                mapping.observed_live_bytes.clone(),
            );
        };

        runtime_native_api_dispatch_route_from_static(
            FeralRuntimeNativeApiDispatchRouteStatus::ReadyForGuardedBackendDispatch,
            self,
            Some(mapping.runtime_vmaddr),
            handler_runtime_vmaddr,
            helper_runtime_vmaddr,
            mapping.observed_live_bytes.clone(),
        )
    }
}

impl FeralRuntimeNativeApiDispatchRoute {
    pub fn console_command_call_plan(
        &self,
        args: impl Into<String>,
    ) -> FeralConsoleCommandCallPlan {
        let status = if self.status
            != FeralRuntimeNativeApiDispatchRouteStatus::ReadyForGuardedBackendDispatch
        {
            FeralConsoleCommandCallPlanStatus::RuntimeRouteNotReady
        } else if self.native_entrypoint_kind != Some(FeralNativeEntrypointKind::ConsoleCommand) {
            FeralConsoleCommandCallPlanStatus::UnsupportedNativeEntrypoint
        } else {
            FeralConsoleCommandCallPlanStatus::ReadyForGuardedExecutor
        };

        FeralConsoleCommandCallPlan {
            status,
            command_name: self.command_name.clone(),
            args: args.into(),
            runtime_table_base_vmaddr: self.runtime_data_vmaddr,
            helper_runtime_vmaddr: self.helper_runtime_vmaddr,
            error_buffer_len: EOP_CONSOLE_ERROR_BUFFER_LEN,
            fallback_error: EOP_CONSOLE_ERROR_FALLBACK,
            source_upstream: self.source_upstream,
        }
    }

    pub fn script_command_call_plan(&self, args: impl Into<String>) -> FeralScriptCommandCallPlan {
        let args = args.into();
        let full_command = format!("{} {}", self.command_name, args);
        let status = if self.status
            != FeralRuntimeNativeApiDispatchRouteStatus::ReadyForGuardedBackendDispatch
        {
            FeralScriptCommandCallPlanStatus::RuntimeRouteNotReady
        } else if self.native_entrypoint_kind != Some(FeralNativeEntrypointKind::ScriptCommand) {
            FeralScriptCommandCallPlanStatus::UnsupportedNativeEntrypoint
        } else {
            FeralScriptCommandCallPlanStatus::ReadyForGuardedExecutor
        };

        FeralScriptCommandCallPlan {
            status,
            command_name: self.command_name.clone(),
            args,
            full_command,
            // Source basis: upstream `gameHelpers::scriptCommand` creates
            // `std::string(command) + " " + args`, then seeds `fakeTextInput`
            // with `strlen(command) + 0x8`.
            fake_text_start_offset: self.command_name.len() + 0x8,
            runtime_registration_context_vmaddr: self.runtime_data_vmaddr,
            handler_runtime_vmaddr: self.handler_runtime_vmaddr,
            helper_runtime_vmaddr: self.helper_runtime_vmaddr,
            source_upstream: self.source_upstream,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralTrampolinePlan {
    pub status: FeralTrampolinePlanStatus,
    pub function_trampolines: Vec<FeralFunctionTrampolinePlan>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralTrampolinePlanStatus {
    IncompletePatchPlan,
    ReadyForRuntimeShimResolution,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralFunctionTrampolinePlan {
    pub target_vmaddr: u64,
    pub helper_kind: FeralHelperSignatureKind,
    pub function_file_offset: usize,
    pub overwrite_len: usize,
    pub relocated_instruction_count: usize,
    pub relocated_prologue_bytes: Vec<u8>,
    pub return_vmaddr: u64,
    pub return_jump_bytes: Vec<u8>,
    pub trampoline_bytes: Vec<u8>,
    pub allocation: FeralTrampolineAllocationPlan,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralTrampolineAllocationPlan {
    pub requested_size: usize,
    pub page_aligned_size: usize,
    pub protection_sequence: Vec<FeralTrampolineMemoryProtection>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralTrampolineMemoryProtection {
    ReadWrite,
    ReadExecute,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralRuntimeAddressMappingPlan {
    pub status: FeralRuntimeAddressMappingStatus,
    pub image_vmaddr_slide: i64,
    pub function_mappings: Vec<FeralRuntimeFunctionMapping>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralRuntimeAddressMappingStatus {
    IncompleteTrampolinePlan,
    InvalidImageSlide,
    MissingLivePrologue,
    LivePrologueMismatch,
    ReadyForGuardedRuntimeInstall,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralRuntimeFunctionMapping {
    pub status: FeralRuntimeFunctionMappingStatus,
    pub helper_kind: FeralHelperSignatureKind,
    pub function_file_offset: usize,
    pub overwrite_len: usize,
    pub static_target_vmaddr: u64,
    pub runtime_target_vmaddr: u64,
    pub static_return_vmaddr: u64,
    pub runtime_return_vmaddr: u64,
    pub expected_prologue_bytes: Vec<u8>,
    pub observed_prologue_bytes: Vec<u8>,
    pub runtime_trampoline_bytes: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralRuntimeFunctionMappingStatus {
    Ready,
    MissingLivePrologue,
    LivePrologueMismatch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralNoopShimTarget {
    pub helper_kind: FeralHelperSignatureKind,
    pub shim_vmaddr: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralNoopShimHarnessPlan {
    pub status: FeralNoopShimHarnessStatus,
    pub function_shims: Vec<FeralNoopShimFunctionPlan>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralNoopShimHarnessStatus {
    IncompleteTrampolinePlan,
    MissingShimTarget,
    ReadyForNoopHarness,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralNoopShimFunctionPlan {
    pub target_vmaddr: u64,
    pub helper_kind: FeralHelperSignatureKind,
    pub function_file_offset: usize,
    pub overwrite_len: usize,
    pub shim_vmaddr: u64,
    pub patch_preview_bytes: Vec<u8>,
    pub trampoline_return_vmaddr: u64,
    pub trampoline_bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralCallThroughTarget {
    pub helper_kind: FeralHelperSignatureKind,
    pub trampoline_vmaddr: u64,
}

pub type FeralCommandRegistrationCallThrough =
    unsafe extern "C" fn(*mut c_void, *const c_char, *const c_void);
pub type FeralConsoleTableRegistrationCallThrough =
    unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void);
type FeralScriptCommandAllocationHelperCall = unsafe extern "C" fn(usize) -> *mut c_void;
type FeralScriptCommandObjectFactoryCall = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type FeralScriptCommandObjectMethodCall = unsafe extern "C" fn(*mut c_void);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralCallThroughConfigurationStatus {
    MissingCommandRegistration,
    MissingConsoleTableRegistration,
    Ready,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralGuardedNoopInstallPlan {
    pub status: FeralGuardedNoopInstallStatus,
    pub function_shims: Vec<FeralGuardedNoopFunctionPlan>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralGuardedNoopInstallStatus {
    IncompleteNoopHarness,
    MissingCallThroughTrampoline,
    ReadyForGuardedInstall,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralGuardedNoopFunctionPlan {
    pub target_vmaddr: u64,
    pub helper_kind: FeralHelperSignatureKind,
    pub function_file_offset: usize,
    pub overwrite_len: usize,
    pub shim_vmaddr: u64,
    pub patch_preview_bytes: Vec<u8>,
    pub call_through_trampoline_vmaddr: u64,
    pub trampoline_return_vmaddr: u64,
}

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralLocalPatchTarget {
    pub helper_kind: FeralHelperSignatureKind,
    pub target_vmaddr: u64,
    pub overwrite_len: usize,
}

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeralExecutableTrampolineError {
    EmptyTrampoline,
    AllocationFailed { errno: Option<i32> },
    ProtectReadExecuteFailed { errno: Option<i32> },
}

#[cfg(target_os = "macos")]
#[derive(Debug)]
pub struct FeralExecutableTrampoline {
    ptr: NonNull<u8>,
    len: usize,
    protection: FeralTrampolineMemoryProtection,
}

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeralInlinePatchError {
    InvalidTargetAddress,
    InvalidOverwriteLength {
        overwrite_len: usize,
    },
    ProtectReadWriteFailed {
        failure: FeralMemoryProtectionFailure,
    },
    ProtectReadExecuteFailed {
        failure: FeralMemoryProtectionFailure,
    },
}

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralMemoryProtectionFailure {
    pub mprotect_errno: Option<i32>,
    pub mach_vm_protect_return: Option<i32>,
}

#[cfg(target_os = "macos")]
#[derive(Debug)]
pub struct FeralInlinePatch {
    target: NonNull<u8>,
    overwrite_len: usize,
    original_bytes: Vec<u8>,
    page_start: usize,
    page_len: usize,
}

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeralLocalGuardedHookHarnessError {
    IncompleteTrampolinePlan {
        status: FeralTrampolinePlanStatus,
    },
    MissingLocalPatchTarget {
        helper_kind: FeralHelperSignatureKind,
    },
    LocalPatchTargetTooShort {
        helper_kind: FeralHelperSignatureKind,
        overwrite_len: usize,
        required_len: usize,
    },
    InvalidInstallPlan {
        status: FeralGuardedNoopInstallStatus,
    },
    TrampolineAllocation {
        helper_kind: FeralHelperSignatureKind,
        error: FeralExecutableTrampolineError,
    },
    TrampolineProtect {
        helper_kind: FeralHelperSignatureKind,
        error: FeralExecutableTrampolineError,
    },
    CallThroughConfiguration {
        status: FeralCallThroughConfigurationStatus,
    },
    InlinePatch {
        helper_kind: FeralHelperSignatureKind,
        error: FeralInlinePatchError,
    },
}

#[cfg(target_os = "macos")]
#[derive(Debug)]
pub struct FeralLocalGuardedHookHarness {
    status: FeralGuardedNoopInstallStatus,
    call_through_targets: Vec<FeralCallThroughTarget>,
    _trampolines: Vec<FeralExecutableTrampoline>,
    patches: Vec<FeralInlinePatch>,
}

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeralRuntimeGuardedHookHarnessError {
    AddressMappingNotReady {
        status: FeralRuntimeAddressMappingStatus,
    },
    FunctionMappingNotReady {
        helper_kind: FeralHelperSignatureKind,
        status: FeralRuntimeFunctionMappingStatus,
    },
    MissingShimTarget {
        helper_kind: FeralHelperSignatureKind,
    },
    TrampolineAllocation {
        helper_kind: FeralHelperSignatureKind,
        error: FeralExecutableTrampolineError,
    },
    TrampolineProtect {
        helper_kind: FeralHelperSignatureKind,
        error: FeralExecutableTrampolineError,
    },
    CallThroughConfiguration {
        status: FeralCallThroughConfigurationStatus,
    },
    InlinePatch {
        helper_kind: FeralHelperSignatureKind,
        error: FeralInlinePatchError,
    },
}

#[cfg(target_os = "macos")]
#[derive(Debug)]
pub struct FeralRuntimeGuardedHookHarness {
    status: FeralRuntimeAddressMappingStatus,
    call_through_targets: Vec<FeralCallThroughTarget>,
    _trampolines: Vec<FeralExecutableTrampoline>,
    patches: Vec<FeralInlinePatch>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralNativeHookPlanStatus {
    IncompleteEvidence,
    ReadyForShimDesign,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralHelperSignature {
    pub target_vmaddr: u64,
    pub kind: FeralHelperSignatureKind,
    pub confidence: FeralHelperSignatureConfidence,
    pub observed_call_sites: usize,
    pub arguments: Vec<FeralHelperArgumentRole>,
    pub evidence: Vec<FeralHelperSignatureEvidence>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralHelperSignatureKind {
    CommandRegistration,
    ConsoleTableRegistration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralHelperSignatureConfidence {
    Medium,
    High,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeralHelperArgumentRole {
    pub argument_index: usize,
    pub register: &'static str,
    pub role: FeralHelperArgumentRoleKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralHelperArgumentRoleKind {
    RegistrationContext,
    CommandNameCString,
    HandlerFunction,
    ConsoleContext,
    ConsoleTableBase,
    ConsoleVariantPayload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeralHelperSignatureEvidence {
    CallsiteCommandNameArgument {
        count: usize,
    },
    CallsiteHandlerArgument {
        count: usize,
    },
    BodySavesCommandNameFromRsi,
    BodySavesHandlerFromRdx,
    CallsiteTableEntries {
        count: usize,
    },
    CallsiteRdiFromRbx {
        count: usize,
    },
    CallsiteRsiTableBase {
        count: usize,
    },
    BodyAliasesRbxFromRdi,
    BodyReadsArgumentField {
        argument_index: usize,
        displacement: i32,
        width_bits: u16,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedCallStringXref {
    pub register: String,
    pub source_section: String,
    pub load_displacement_file_offset: usize,
    pub load_displacement_vmaddr: u64,
    pub load_instruction: Option<RipRelativeInstruction>,
    pub target_file_offset: usize,
    pub target_vmaddr: u64,
    pub target_section: String,
    pub target_preview: String,
    pub store_displacement_file_offset: usize,
    pub store_displacement_vmaddr: u64,
    pub store_instruction: Option<RipRelativeInstruction>,
    pub store_target_file_offset: usize,
    pub store_target_vmaddr: u64,
    pub store_target_section: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallTableEntryCandidate {
    pub helper_target_vmaddr: u64,
    pub entry_base_file_offset: usize,
    pub entry_base_vmaddr: u64,
    pub entry_section: String,
    pub string_fields: Vec<TableStringField>,
    pub immediate_fields: Vec<TableImmediateField>,
    pub register_fields: Vec<TableRegisterField>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableStringField {
    pub field_offset: u64,
    pub source_file_offset: usize,
    pub source_vmaddr: u64,
    pub string_file_offset: usize,
    pub string_vmaddr: u64,
    pub string_section: String,
    pub preview: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableImmediateField {
    pub field_offset: u64,
    pub store_file_offset: usize,
    pub store_vmaddr: u64,
    pub value_i32: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableRegisterField {
    pub field_offset: u64,
    pub store_file_offset: usize,
    pub store_vmaddr: u64,
    pub register: String,
    pub constant_i64: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RipRelativeInstruction {
    pub kind: RipRelativeInstructionKind,
    pub start_file_offset: usize,
    pub start_vmaddr: u64,
    pub length: usize,
    pub reg_operand: Option<String>,
    pub opcode_bytes: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RipRelativeInstructionKind {
    Lea,
    MovLoad,
    MovStore,
    Compare,
    GroupWithImmediate,
    IndirectGroup,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingStringLoad {
    register: String,
    source_section: String,
    displacement_file_offset: usize,
    displacement_vmaddr: u64,
    instruction: RipRelativeInstruction,
    target_file_offset: usize,
    target_vmaddr: u64,
    target_section: String,
    target_preview: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedRegisterMemoryAccess {
    access_kind: FunctionMemoryAccessKind,
    base_register: String,
    value_register: String,
    displacement: i32,
    width_bits: u16,
    instruction_vmaddr: u64,
    opcode_bytes: Vec<u8>,
    length: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FunctionAbiScanWindow {
    code_section: MachOSection,
    function_file_offset: usize,
    function_scan_len: usize,
    relative_calls: Vec<FunctionRelativeCall>,
    register_moves: Vec<FunctionRegisterMove>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RipRelativeDataAccess {
    access_kind: FunctionMemoryAccessKind,
    target_vmaddr: u64,
    target_segment_name: Option<String>,
    instruction_file_offset: usize,
    instruction_vmaddr: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateHelperFunction {
    pub target_vmaddr: u64,
    pub observed_call_sites: usize,
    pub anchor_names: Vec<&'static str>,
    pub function_start_vmaddr: Option<u64>,
    pub next_function_start_vmaddr: Option<u64>,
    pub function_file_offset: Option<usize>,
    pub function_byte_len: Option<usize>,
    pub rip_relative_string_xrefs: Vec<FunctionStringXref>,
    pub relative_calls: Vec<FunctionRelativeCall>,
    pub register_moves: Vec<FunctionRegisterMove>,
    pub memory_accesses: Vec<FunctionMemoryAccess>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionStringXref {
    pub source_section: String,
    pub displacement_file_offset: usize,
    pub displacement_vmaddr: u64,
    pub instruction: Option<RipRelativeInstruction>,
    pub target_file_offset: usize,
    pub target_vmaddr: u64,
    pub target_section: String,
    pub target_preview: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionRelativeCall {
    pub call_file_offset: usize,
    pub call_vmaddr: u64,
    pub target_vmaddr: u64,
    pub target_function_start_vmaddr: Option<u64>,
    pub target_next_function_start_vmaddr: Option<u64>,
    pub offset_from_function_start: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionRegisterMove {
    pub destination_register: String,
    pub source_register: String,
    pub instruction_file_offset: usize,
    pub instruction_vmaddr: u64,
    pub opcode_bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionMemoryAccess {
    pub access_kind: FunctionMemoryAccessKind,
    pub argument_index: Option<usize>,
    pub base_register: String,
    pub value_register: String,
    pub displacement: i32,
    pub width_bits: u16,
    pub instruction_file_offset: usize,
    pub instruction_vmaddr: u64,
    pub opcode_bytes: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FunctionMemoryAccessKind {
    Read,
    Write,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MachOSegment {
    segname: String,
    vmaddr: u64,
    vmsize: u64,
    fileoff: u64,
    filesize: u64,
    maxprot: i32,
    initprot: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MachOSection {
    sectname: String,
    segname: String,
    addr: u64,
    size: u64,
    offset: usize,
    flags: u32,
}

impl MachOSection {
    fn display_name(&self) -> String {
        format!("{},{}", self.segname, self.sectname)
    }

    fn contains_instructions(&self) -> bool {
        self.flags & (S_ATTR_PURE_INSTRUCTIONS | S_ATTR_SOME_INSTRUCTIONS) != 0
            || (self.segname == "__TEXT" && self.sectname == "__text")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MacOsHookProbeVerdict {
    ReadyForAddressMapping,
    WrongArchitecture,
    MissingRequiredAnchors,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacOsHookProbe {
    pub architecture: ProcessArchitecture,
    pub required_command_anchors: Vec<HookAnchor>,
    pub optional_command_anchors: Vec<HookAnchor>,
    pub structural_hook_anchors: Vec<HookAnchor>,
    pub candidate_helper_functions: Vec<CandidateHelperFunction>,
}

impl MacOsHookProbe {
    pub fn from_file(path: impl AsRef<Path>) -> std::io::Result<Self> {
        let bytes = std::fs::read(path)?;
        Ok(Self::from_bytes(&bytes))
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        let segments = macho_segments(bytes);
        let sections = macho_sections(bytes);
        let function_starts = macho_function_starts(bytes, &segments);
        let required_command_anchors = scan_anchors(
            bytes,
            &segments,
            &sections,
            &function_starts,
            REQUIRED_COMMAND_ANCHORS,
        );
        let optional_command_anchors = scan_anchors(
            bytes,
            &segments,
            &sections,
            &function_starts,
            OPTIONAL_COMMAND_ANCHORS,
        );
        let structural_hook_anchors = scan_anchors(
            bytes,
            &segments,
            &sections,
            &function_starts,
            STRUCTURAL_HOOK_ANCHORS,
        );
        let candidate_helper_functions = classify_candidate_helper_functions(
            bytes,
            &sections,
            &function_starts,
            [
                required_command_anchors.as_slice(),
                optional_command_anchors.as_slice(),
                structural_hook_anchors.as_slice(),
            ],
        );
        Self {
            architecture: macho_architecture(bytes),
            required_command_anchors,
            optional_command_anchors,
            structural_hook_anchors,
            candidate_helper_functions,
        }
    }

    pub fn required_present_count(&self) -> usize {
        self.required_command_anchors
            .iter()
            .filter(|anchor| anchor.present)
            .count()
    }

    pub fn structural_present_count(&self) -> usize {
        self.structural_hook_anchors
            .iter()
            .filter(|anchor| anchor.present)
            .count()
    }

    pub fn all_required_command_anchors_present(&self) -> bool {
        self.required_present_count() == self.required_command_anchors.len()
    }

    pub fn has_script_command_anchor_set(&self) -> bool {
        self.anchor_present("set_event_counter")
            && self.anchor_present("disable_shortcuts")
            && self.anchor_present("N6SCRIPT17SET_EVENT_COUNTERE")
    }

    pub fn has_console_command_anchor_set(&self) -> bool {
        self.anchor_present("console_command")
            && self.anchor_present("reset_display")
            && self.anchor_present("documentation/console_commands.txt")
    }

    pub fn verdict(&self) -> MacOsHookProbeVerdict {
        if self.architecture != ProcessArchitecture::X86_64 {
            MacOsHookProbeVerdict::WrongArchitecture
        } else if !self.all_required_command_anchors_present() {
            MacOsHookProbeVerdict::MissingRequiredAnchors
        } else {
            MacOsHookProbeVerdict::ReadyForAddressMapping
        }
    }

    pub fn feral_native_hook_plan(&self) -> FeralNativeHookPlan {
        let helper_signatures = self
            .candidate_helper_functions
            .iter()
            .filter_map(|helper| self.classify_feral_helper_signature(helper))
            .collect::<Vec<_>>();
        let has_command_registration = helper_signatures
            .iter()
            .any(|signature| signature.kind == FeralHelperSignatureKind::CommandRegistration);
        let has_console_table_registration = helper_signatures
            .iter()
            .any(|signature| signature.kind == FeralHelperSignatureKind::ConsoleTableRegistration);
        let status = if self.verdict() == MacOsHookProbeVerdict::ReadyForAddressMapping
            && has_command_registration
            && has_console_table_registration
        {
            FeralNativeHookPlanStatus::ReadyForShimDesign
        } else {
            FeralNativeHookPlanStatus::IncompleteEvidence
        };

        FeralNativeHookPlan {
            status,
            helper_signatures,
        }
    }

    pub fn feral_dry_run_patch_plan(&self, bytes: &[u8]) -> FeralDryRunPatchPlan {
        let hook_plan = self.feral_native_hook_plan();
        if hook_plan.status != FeralNativeHookPlanStatus::ReadyForShimDesign {
            return FeralDryRunPatchPlan {
                status: FeralDryRunPatchPlanStatus::IncompleteHookPlan,
                function_patches: Vec::new(),
            };
        }

        let mut function_patches = Vec::new();
        for signature in &hook_plan.helper_signatures {
            let Some(helper) = self
                .candidate_helper_functions
                .iter()
                .find(|helper| helper.target_vmaddr == signature.target_vmaddr)
            else {
                return incomplete_dry_run_patch_plan();
            };
            let Some(function_file_offset) = helper.function_file_offset else {
                return incomplete_dry_run_patch_plan();
            };
            let Some((overwrite_len, relocated_instruction_count)) =
                patchable_absolute_jump_window(bytes, function_file_offset)
            else {
                return incomplete_dry_run_patch_plan();
            };
            function_patches.push(FeralFunctionPatchPlan {
                target_vmaddr: signature.target_vmaddr,
                helper_kind: signature.kind,
                function_file_offset,
                overwrite_len,
                relocated_instruction_count,
                patch_encoding: FeralPatchEncoding::X86_64AbsoluteJump12,
            });
        }

        FeralDryRunPatchPlan {
            status: FeralDryRunPatchPlanStatus::ReadyForDryRunOnly,
            function_patches,
        }
    }

    pub fn feral_inline_patch_protection_plan(
        &self,
        bytes: &[u8],
    ) -> FeralInlinePatchProtectionPlan {
        let patch_plan = self.feral_dry_run_patch_plan(bytes);
        if patch_plan.status != FeralDryRunPatchPlanStatus::ReadyForDryRunOnly {
            return FeralInlinePatchProtectionPlan {
                status: FeralInlinePatchProtectionPlanStatus::IncompletePatchPlan,
                function_targets: Vec::new(),
            };
        }

        let segments = macho_segments(bytes);
        let function_targets = patch_plan
            .function_patches
            .iter()
            .map(|patch| {
                let segment = vmaddr_to_segment(&segments, patch.target_vmaddr);
                let status = match segment {
                    Some(segment) if segment.maxprot & MACH_VM_PROT_WRITE != 0 => {
                        FeralFunctionPatchProtectionStatus::WritableMaxProtection
                    }
                    Some(_) => {
                        FeralFunctionPatchProtectionStatus::WriteDeniedBySegmentMaxProtection
                    }
                    None => FeralFunctionPatchProtectionStatus::MissingSegment,
                };
                FeralFunctionPatchProtection {
                    target_vmaddr: patch.target_vmaddr,
                    helper_kind: patch.helper_kind,
                    segment_name: segment.map(|segment| segment.segname.clone()),
                    segment_max_protection: segment.map(|segment| segment.maxprot),
                    segment_initial_protection: segment.map(|segment| segment.initprot),
                    status,
                }
            })
            .collect::<Vec<_>>();

        let status = if function_targets.iter().all(|target| {
            target.status == FeralFunctionPatchProtectionStatus::WritableMaxProtection
        }) {
            FeralInlinePatchProtectionPlanStatus::ReadyForInlinePatch
        } else {
            FeralInlinePatchProtectionPlanStatus::InlinePatchDeniedBySegmentMaxProtection
        };

        FeralInlinePatchProtectionPlan {
            status,
            function_targets,
        }
    }

    pub fn feral_native_command_catalog(&self) -> FeralNativeCommandCatalog {
        let hook_plan = self.feral_native_hook_plan();
        if hook_plan.status != FeralNativeHookPlanStatus::ReadyForShimDesign {
            return FeralNativeCommandCatalog {
                status: FeralNativeCommandCatalogStatus::IncompleteHookPlan,
                script_commands: Vec::new(),
                console_commands: Vec::new(),
            };
        }

        let mut script_commands = BTreeMap::<String, FeralScriptCommandRegistration>::new();
        let mut console_commands = BTreeMap::<String, FeralConsoleCommandTableEntry>::new();
        for anchor in self
            .required_command_anchors
            .iter()
            .chain(self.optional_command_anchors.iter())
            .chain(self.structural_hook_anchors.iter())
        {
            for xref in &anchor.rip_relative_xrefs {
                for call in &xref.nearby_relative_calls {
                    if let Some(registration) = script_command_registration_from_call(call) {
                        script_commands
                            .entry(registration.command_name.clone())
                            .or_insert(registration);
                    }
                    if let Some(entry) = console_command_table_entry_from_call(call) {
                        console_commands
                            .entry(entry.command_name.clone())
                            .or_insert(entry);
                    }
                }
            }
        }

        FeralNativeCommandCatalog {
            status: FeralNativeCommandCatalogStatus::ReadyForStaticDispatchPlanning,
            script_commands: script_commands.into_values().collect(),
            console_commands: console_commands.into_values().collect(),
        }
    }

    pub fn feral_catalog_data_seam_plan(&self, bytes: &[u8]) -> FeralCatalogDataSeamPlan {
        let catalog = self.feral_native_command_catalog();
        if catalog.status != FeralNativeCommandCatalogStatus::ReadyForStaticDispatchPlanning {
            return FeralCatalogDataSeamPlan {
                status: FeralCatalogDataSeamPlanStatus::IncompleteCatalog,
                targets: Vec::new(),
            };
        }

        let segments = macho_segments(bytes);
        let mut targets = Vec::new();
        for registration in &catalog.script_commands {
            if let Some(static_vmaddr) = registration.registration_context_vmaddr {
                targets.push(catalog_data_seam_target(
                    &segments,
                    registration.command_name.clone(),
                    FeralCatalogDataSeamTargetKind::ScriptRegistrationContext,
                    static_vmaddr,
                ));
            }
        }
        for entry in &catalog.console_commands {
            targets.push(catalog_data_seam_target(
                &segments,
                entry.command_name.clone(),
                FeralCatalogDataSeamTargetKind::ConsoleTableBase,
                entry.table_base_vmaddr,
            ));
        }
        targets.sort_by(|left, right| {
            left.command_name
                .cmp(&right.command_name)
                .then_with(|| format!("{:?}", left.kind).cmp(&format!("{:?}", right.kind)))
                .then_with(|| left.static_vmaddr.cmp(&right.static_vmaddr))
        });

        let status = if targets
            .iter()
            .all(|target| target.status == FeralCatalogDataSeamTargetStatus::WritableDataSegment)
        {
            FeralCatalogDataSeamPlanStatus::ReadyForLiveDataSeamValidation
        } else {
            FeralCatalogDataSeamPlanStatus::DataSeamDeniedBySegmentProtection
        };

        FeralCatalogDataSeamPlan { status, targets }
    }

    pub fn feral_dispatch_data_layout_plan(&self, bytes: &[u8]) -> FeralDispatchDataLayoutPlan {
        let catalog = self.feral_native_command_catalog();
        if catalog.status != FeralNativeCommandCatalogStatus::ReadyForStaticDispatchPlanning {
            return FeralDispatchDataLayoutPlan {
                status: FeralDispatchDataLayoutPlanStatus::IncompleteCatalog,
                source_contracts: feral_eop_native_call_contracts(),
                script_commands: Vec::new(),
                console_commands: Vec::new(),
            };
        }

        let data_seam_plan = self.feral_catalog_data_seam_plan(bytes);
        let data_seams = data_seam_plan
            .targets
            .iter()
            .map(|target| ((target.command_name.as_str(), target.kind), target))
            .collect::<BTreeMap<_, _>>();

        let script_commands = catalog
            .script_commands
            .iter()
            .map(|registration| script_command_dispatch_layout(registration, &data_seams))
            .collect::<Vec<_>>();
        let console_commands = catalog
            .console_commands
            .iter()
            .map(|entry| console_command_dispatch_layout(entry, &data_seams))
            .collect::<Vec<_>>();

        let all_layouts_ready = script_commands.iter().all(|layout| {
            layout.status == FeralScriptCommandDispatchLayoutStatus::ReadyForBackendRoutingDesign
        }) && console_commands.iter().all(|layout| {
            layout.status == FeralConsoleCommandDispatchLayoutStatus::ReadyForBackendRoutingDesign
        });
        let status = if script_commands.is_empty() && console_commands.is_empty() {
            FeralDispatchDataLayoutPlanStatus::NoDispatchLayouts
        } else if all_layouts_ready {
            FeralDispatchDataLayoutPlanStatus::ReadyForBackendRoutingDesign
        } else {
            FeralDispatchDataLayoutPlanStatus::PartialDispatchLayouts
        };

        FeralDispatchDataLayoutPlan {
            status,
            source_contracts: feral_eop_native_call_contracts(),
            script_commands,
            console_commands,
        }
    }

    pub fn feral_native_call_abi_plan(&self, bytes: &[u8]) -> FeralNativeCallAbiPlan {
        let layout_plan = self.feral_dispatch_data_layout_plan(bytes);
        if matches!(
            layout_plan.status,
            FeralDispatchDataLayoutPlanStatus::IncompleteCatalog
                | FeralDispatchDataLayoutPlanStatus::NoDispatchLayouts
        ) {
            return FeralNativeCallAbiPlan {
                status: FeralNativeCallAbiPlanStatus::LayoutPlanNotReady,
                script_handlers: Vec::new(),
                console_dispatcher: FeralConsoleDispatcherAbi {
                    status: FeralConsoleDispatcherAbiStatus::MissingConsoleLayout,
                    registration_helper_vmaddr: None,
                    registration_helper_argument_reads: 0,
                    registration_helper_relative_call_count: 0,
                    evidence: "dispatch layout is not ready".to_owned(),
                },
            };
        }

        let segments = macho_segments(bytes);
        let sections = macho_instruction_scan_sections(bytes, &segments);
        let function_starts = macho_function_starts(bytes, &segments);
        let script_handlers = layout_plan
            .script_commands
            .iter()
            .map(|layout| script_command_handler_abi(bytes, &sections, &function_starts, layout))
            .collect::<Vec<_>>();
        let console_dispatcher = console_dispatcher_abi(self, &layout_plan);
        let status = if script_handlers.is_empty() {
            FeralNativeCallAbiPlanStatus::NoScriptHandlers
        } else {
            FeralNativeCallAbiPlanStatus::PartialAbiEvidence
        };

        FeralNativeCallAbiPlan {
            status,
            script_handlers,
            console_dispatcher,
        }
    }

    pub fn feral_script_command_object_factory_abi(
        &self,
        bytes: &[u8],
        command_name: &str,
    ) -> FeralScriptCommandObjectFactoryAbi {
        let layout_plan = self.feral_dispatch_data_layout_plan(bytes);
        let Some(layout) = layout_plan
            .script_commands
            .iter()
            .find(|layout| layout.command_name == command_name)
        else {
            return script_command_object_factory_abi_not_ready(
                FeralScriptCommandObjectFactoryAbiStatus::UnknownCommand,
                command_name,
                None,
                Vec::new(),
            );
        };

        let segments = macho_segments(bytes);
        let sections = macho_instruction_scan_sections(bytes, &segments);
        let function_starts = macho_function_starts(bytes, &segments);
        let handler_abi = script_command_handler_abi(bytes, &sections, &function_starts, layout);
        if handler_abi.status
            != FeralScriptCommandHandlerAbiStatus::ReadyForGuardedParserExecutorDesign
        {
            return script_command_object_factory_abi_not_ready(
                FeralScriptCommandObjectFactoryAbiStatus::NativeCallAbiNotReady,
                &layout.command_name,
                Some(layout.handler_vmaddr),
                layout.source_contract_lua_paths.clone(),
            );
        }

        let Some(scan) = function_abi_scan_window_at_vmaddr(
            bytes,
            &sections,
            &function_starts,
            layout.handler_vmaddr,
            SCRIPT_OBJECT_FACTORY_ABI_SCAN_BYTES,
        ) else {
            return script_command_object_factory_abi_not_ready(
                FeralScriptCommandObjectFactoryAbiStatus::MissingHandlerBody,
                &layout.command_name,
                Some(layout.handler_vmaddr),
                layout.source_contract_lua_paths.clone(),
            );
        };

        script_command_object_factory_abi_from_scan(bytes, layout, &handler_abi, &scan)
    }

    pub fn feral_script_parser_input_abi(
        &self,
        bytes: &[u8],
        command_name: &str,
    ) -> FeralScriptParserInputAbi {
        let object_factory_abi = self.feral_script_command_object_factory_abi(bytes, command_name);
        if object_factory_abi.status
            != FeralScriptCommandObjectFactoryAbiStatus::ReadyForGuardedObjectFactoryDesign
        {
            return script_parser_input_abi_with_status(
                FeralScriptParserInputAbiStatus::ObjectFactoryAbiNotReady,
                command_name,
                Vec::new(),
            );
        }

        let segments = macho_segments(bytes);
        let sections = macho_instruction_scan_sections(bytes, &segments);
        let function_starts = macho_function_starts(bytes, &segments);
        let Some(handler_vmaddr) = object_factory_abi.handler_vmaddr else {
            return script_parser_input_abi_with_status(
                FeralScriptParserInputAbiStatus::ObjectFactoryAbiNotReady,
                command_name,
                Vec::new(),
            );
        };
        let Some(handler_scan) = function_abi_scan_window_at_vmaddr(
            bytes,
            &sections,
            &function_starts,
            handler_vmaddr,
            SCRIPT_OBJECT_FACTORY_ABI_SCAN_BYTES,
        ) else {
            return script_parser_input_abi_with_status(
                FeralScriptParserInputAbiStatus::ObjectFactoryAbiNotReady,
                command_name,
                Vec::new(),
            );
        };

        let parser_save = handler_scan.register_moves.iter().find(|register_move| {
            register_move.source_register == "rdi" && register_move.destination_register != "rdi"
        });
        let observed_access_offsets = parser_input_access_offsets_from_handler_calls(
            bytes,
            &sections,
            &function_starts,
            &handler_scan,
            object_factory_abi.constructor_helper_vmaddr,
            parser_save,
        );
        let required_offsets = [0x10, 0x20, 0x30, 0x38, 0x40];
        let status = if required_offsets
            .iter()
            .all(|offset| observed_access_offsets.contains(offset))
        {
            FeralScriptParserInputAbiStatus::ReadyForGuardedParserInputLayoutDesign
        } else {
            FeralScriptParserInputAbiStatus::MissingRequiredParserAccessEvidence
        };

        script_parser_input_abi_with_status(status, command_name, observed_access_offsets)
    }

    pub fn feral_script_parser_path_abi(
        &self,
        bytes: &[u8],
        command_name: &str,
    ) -> FeralScriptParserPathAbi {
        let object_factory_abi = self.feral_script_command_object_factory_abi(bytes, command_name);
        if object_factory_abi.status
            != FeralScriptCommandObjectFactoryAbiStatus::ReadyForGuardedObjectFactoryDesign
        {
            return script_parser_path_abi_with_status(
                FeralScriptParserPathAbiStatus::ObjectFactoryAbiNotReady,
                command_name,
                None,
                None,
                None,
                None,
            );
        }

        let Some(constructor_helper_vmaddr) = object_factory_abi.constructor_helper_vmaddr else {
            return script_parser_path_abi_with_status(
                FeralScriptParserPathAbiStatus::MissingConstructorHelperBody,
                command_name,
                None,
                None,
                None,
                None,
            );
        };

        let segments = macho_segments(bytes);
        let sections = macho_instruction_scan_sections(bytes, &segments);
        let function_starts = macho_function_starts(bytes, &segments);
        let Some(constructor_scan) = function_abi_scan_window_at_vmaddr(
            bytes,
            &sections,
            &function_starts,
            constructor_helper_vmaddr,
            SCRIPT_PARSER_PATH_ABI_SCAN_BYTES,
        ) else {
            return script_parser_path_abi_with_status(
                FeralScriptParserPathAbiStatus::MissingConstructorHelperBody,
                command_name,
                Some(constructor_helper_vmaddr),
                None,
                None,
                None,
            );
        };

        let parser_abi = self.feral_script_parser_input_abi(bytes, command_name);
        let unicode_pointer_pointer_offset = parser_abi.unicode_pointer_pointer_offset;
        let script_path_call = constructor_scan.relative_calls.iter().find(|call| {
            helper_body_reads_parser_unicode_pointer_pointer(
                bytes,
                &sections,
                &function_starts,
                call.target_vmaddr,
                unicode_pointer_pointer_offset,
            )
        });
        let Some(script_path_call) = script_path_call else {
            return script_parser_path_abi_with_status(
                FeralScriptParserPathAbiStatus::MissingScriptPathHelperEvidence,
                command_name,
                Some(constructor_helper_vmaddr),
                None,
                None,
                None,
            );
        };

        let object_script_path_field_offset =
            object_script_path_field_offset_before_call(bytes, &constructor_scan, script_path_call);
        let object_path_assign_helper_vmaddr = object_script_path_field_offset.and_then(|_| {
            first_constructor_call_after(&constructor_scan, script_path_call.call_vmaddr)
        });
        let status = if object_path_assign_helper_vmaddr.is_some() {
            FeralScriptParserPathAbiStatus::ReadyForGuardedUnicodePathDesign
        } else {
            FeralScriptParserPathAbiStatus::MissingObjectPathAssignHelperEvidence
        };

        script_parser_path_abi_with_status(
            status,
            command_name,
            Some(constructor_helper_vmaddr),
            Some(script_path_call.target_vmaddr),
            object_path_assign_helper_vmaddr,
            object_script_path_field_offset,
        )
    }

    pub fn feral_script_parser_unicode_string_abi(
        &self,
        bytes: &[u8],
        command_name: &str,
    ) -> FeralScriptParserUnicodeStringAbi {
        let path_abi = self.feral_script_parser_path_abi(bytes, command_name);
        if path_abi.status != FeralScriptParserPathAbiStatus::ReadyForGuardedUnicodePathDesign {
            return script_parser_unicode_string_abi_with_status(
                FeralScriptParserUnicodeStringAbiStatus::ParserPathAbiNotReady,
                command_name,
                path_abi.script_path_helper_vmaddr,
                path_abi.unicode_pointer_pointer_offset,
                None,
                None,
                0,
            );
        }

        let Some(script_path_helper_vmaddr) = path_abi.script_path_helper_vmaddr else {
            return script_parser_unicode_string_abi_with_status(
                FeralScriptParserUnicodeStringAbiStatus::MissingScriptPathHelperBody,
                command_name,
                None,
                path_abi.unicode_pointer_pointer_offset,
                None,
                None,
                0,
            );
        };

        let segments = macho_segments(bytes);
        let sections = macho_instruction_scan_sections(bytes, &segments);
        let function_starts = macho_function_starts(bytes, &segments);
        let Some(path_helper_scan) = function_abi_scan_window_at_vmaddr(
            bytes,
            &sections,
            &function_starts,
            script_path_helper_vmaddr,
            SCRIPT_PARSER_PATH_HELPER_SCAN_BYTES,
        ) else {
            return script_parser_unicode_string_abi_with_status(
                FeralScriptParserUnicodeStringAbiStatus::MissingScriptPathHelperBody,
                command_name,
                Some(script_path_helper_vmaddr),
                path_abi.unicode_pointer_pointer_offset,
                None,
                None,
                0,
            );
        };

        let length_helper_vmaddr = path_helper_scan
            .relative_calls
            .first()
            .map(|call| call.target_vmaddr);
        let buffer_helper_vmaddr = length_helper_vmaddr.and_then(|length_helper_vmaddr| {
            path_helper_scan
                .relative_calls
                .iter()
                .map(|call| call.target_vmaddr)
                .find(|target| *target != length_helper_vmaddr)
        });
        let status = if length_helper_vmaddr.is_none() {
            FeralScriptParserUnicodeStringAbiStatus::MissingLengthHelperEvidence
        } else if buffer_helper_vmaddr.is_none() {
            FeralScriptParserUnicodeStringAbiStatus::MissingBufferHelperEvidence
        } else {
            FeralScriptParserUnicodeStringAbiStatus::ReadyForGuardedUnicodeStringReaderDesign
        };

        script_parser_unicode_string_abi_with_status(
            status,
            command_name,
            Some(script_path_helper_vmaddr),
            path_abi.unicode_pointer_pointer_offset,
            length_helper_vmaddr,
            buffer_helper_vmaddr,
            path_helper_scan.relative_calls.len(),
        )
    }

    pub fn feral_script_command_registry_abi(
        &self,
        bytes: &[u8],
        command_name: &str,
    ) -> FeralScriptCommandRegistryAbiPlan {
        let parser_abi = self.feral_script_parser_input_abi(bytes, command_name);
        if parser_abi.status
            != FeralScriptParserInputAbiStatus::ReadyForGuardedParserInputLayoutDesign
        {
            return script_command_registry_abi_not_ready(
                FeralScriptCommandRegistryAbiStatus::ParserInputAbiNotReady,
                command_name,
                None,
                None,
                None,
            );
        }

        let layout_plan = self.feral_dispatch_data_layout_plan(bytes);
        let Some(layout) = layout_plan
            .script_commands
            .iter()
            .find(|layout| layout.command_name == command_name)
        else {
            return script_command_registry_abi_not_ready(
                FeralScriptCommandRegistryAbiStatus::MissingCommandLayout,
                command_name,
                None,
                None,
                None,
            );
        };

        let segments = macho_segments(bytes);
        let sections = macho_instruction_scan_sections(bytes, &segments);
        let function_starts = macho_function_starts(bytes, &segments);
        let Some(helper_scan) = function_abi_scan_window_at_vmaddr(
            bytes,
            &sections,
            &function_starts,
            layout.helper_target_vmaddr,
            SCRIPT_REGISTRY_ABI_SCAN_BYTES,
        ) else {
            return script_command_registry_abi_not_ready(
                FeralScriptCommandRegistryAbiStatus::MissingRegistrationHelperBody,
                &layout.command_name,
                Some(layout.helper_target_vmaddr),
                layout.registration_context_vmaddr,
                Some(layout.handler_vmaddr),
            );
        };

        script_command_registry_abi_from_scan(
            bytes,
            &segments,
            layout,
            &helper_scan,
            parser_abi.class_pointer_offset,
        )
    }

    pub fn feral_script_command_current_process_readiness_plan_with_reader<F>(
        &self,
        bytes: &[u8],
        runtime_data_seams: &FeralRuntimeCatalogDataSeamPlan,
        lua_path: &str,
        command_name: &str,
        args: impl Into<String>,
        read_live_memory: F,
    ) -> FeralScriptCommandCurrentProcessReadinessPlan
    where
        F: FnMut(u64, usize) -> Option<Vec<u8>>,
    {
        let layout_plan = self.feral_dispatch_data_layout_plan(bytes);
        let runtime_route = layout_plan
            .route_native_api_call(lua_path, command_name)
            .with_runtime_data_seams(runtime_data_seams);
        let call_plan = runtime_route.script_command_call_plan(args);
        let effective_command = call_plan.command_name.as_str();
        let object_abi = self.feral_script_command_object_factory_abi(bytes, effective_command);
        let parser_abi = self.feral_script_parser_input_abi(bytes, effective_command);
        let string_abi = self.feral_script_parser_unicode_string_abi(bytes, effective_command);
        let registry_abi = self.feral_script_command_registry_abi(bytes, effective_command);

        FeralScriptCommandCurrentProcessReadinessPlan::from_components(
            &object_abi,
            &call_plan,
            &parser_abi,
            &string_abi,
            &registry_abi,
            runtime_data_seams.image_vmaddr_slide,
            read_live_memory,
        )
    }

    pub fn feral_script_command_current_process_invocation_plan_with_reader<F>(
        &self,
        bytes: &[u8],
        runtime_data_seams: &FeralRuntimeCatalogDataSeamPlan,
        lua_path: &str,
        command_name: &str,
        args: impl Into<String>,
        mut read_live_memory: F,
    ) -> FeralScriptCommandCurrentProcessInvocationPlan
    where
        F: FnMut(u64, usize) -> Option<Vec<u8>>,
    {
        let args = args.into();
        let layout_plan = self.feral_dispatch_data_layout_plan(bytes);
        let runtime_route = layout_plan
            .route_native_api_call(lua_path, command_name)
            .with_runtime_data_seams(runtime_data_seams);
        let call_plan = runtime_route.script_command_call_plan(args);
        let effective_command = call_plan.command_name.as_str();
        let object_abi = self.feral_script_command_object_factory_abi(bytes, effective_command);
        let parser_abi = self.feral_script_parser_input_abi(bytes, effective_command);
        let string_abi = self.feral_script_parser_unicode_string_abi(bytes, effective_command);
        let registry_abi = self.feral_script_command_registry_abi(bytes, effective_command);

        let readiness = FeralScriptCommandCurrentProcessReadinessPlan::from_components(
            &object_abi,
            &call_plan,
            &parser_abi,
            &string_abi,
            &registry_abi,
            runtime_data_seams.image_vmaddr_slide,
            &mut read_live_memory,
        );

        let runtime_registry = registry_abi
            .with_runtime_reader(runtime_data_seams.image_vmaddr_slide, &mut read_live_memory);
        let registry_lookup = if runtime_registry.status
            == FeralRuntimeScriptCommandRegistryStatus::ReadyForGuardedRegistryLookup
        {
            Some(runtime_registry.lookup_command_class_with_reader(&mut read_live_memory))
        } else {
            None
        };
        let sizing_allocation = registry_lookup.as_ref().map(|registry_lookup| {
            FeralScriptCommandInvocationAllocationPlan::from_components(
                &call_plan,
                &parser_abi,
                &string_abi,
                registry_lookup,
                Some(FERAL_SCRIPT_INVOCATION_READINESS_SIZING_BASE_VMADDR),
            )
        });
        let reservation =
            FeralScriptCommandInvocationMemoryReservationPlan::from_object_factory_abi(
                &object_abi,
                runtime_data_seams.image_vmaddr_slide,
                sizing_allocation
                    .as_ref()
                    .and_then(|plan| plan.total_allocation_bytes),
            );

        FeralScriptCommandCurrentProcessInvocationPlan {
            readiness,
            object_abi,
            call_plan,
            parser_abi,
            string_abi,
            registry_lookup,
            sizing_allocation,
            reservation: Some(reservation),
            source_upstream:
                "M2TWEOP Code/M2TWEOP library/types/gameHelpers.cpp:488-529; types/gameHelpers.h:303-330; gameStringHelpers.cpp:77-101",
            unresolved_live_requirements: vec![
                "execute from a proven Feral-safe dispatch thread or prove current-thread safety",
                "keep the playable backend disabled until broader command coverage is verified",
                "record live failures as diagnostics instead of treating partial execution as playable EOP support",
            ],
        }
    }

    pub fn feral_runtime_catalog_data_seam_plan_with_reader<F>(
        &self,
        bytes: &[u8],
        image_vmaddr_slide: i64,
        mut read_live_memory: F,
    ) -> FeralRuntimeCatalogDataSeamPlan
    where
        F: FnMut(u64, usize) -> Option<Vec<u8>>,
    {
        let static_plan = self.feral_catalog_data_seam_plan(bytes);
        if static_plan.status != FeralCatalogDataSeamPlanStatus::ReadyForLiveDataSeamValidation {
            return FeralRuntimeCatalogDataSeamPlan {
                status: FeralRuntimeCatalogDataSeamStatus::IncompleteStaticDataSeamPlan,
                image_vmaddr_slide,
                target_mappings: Vec::new(),
            };
        }

        let mut status = FeralRuntimeCatalogDataSeamStatus::ReadyForGuardedDataSeamValidation;
        let mut target_mappings = Vec::new();
        for target in &static_plan.targets {
            let Some(runtime_vmaddr) = apply_vmaddr_slide(target.static_vmaddr, image_vmaddr_slide)
            else {
                return FeralRuntimeCatalogDataSeamPlan {
                    status: FeralRuntimeCatalogDataSeamStatus::InvalidImageSlide,
                    image_vmaddr_slide,
                    target_mappings: Vec::new(),
                };
            };
            let read_len = data_seam_runtime_read_len(target.kind);
            let observed_live_bytes = read_live_memory(runtime_vmaddr, read_len)
                .filter(|bytes| bytes.len() == read_len)
                .unwrap_or_default();
            let target_status = if observed_live_bytes.is_empty() {
                status = FeralRuntimeCatalogDataSeamStatus::MissingLiveBytes;
                FeralRuntimeCatalogDataSeamTargetStatus::MissingLiveBytes
            } else {
                FeralRuntimeCatalogDataSeamTargetStatus::Ready
            };
            target_mappings.push(FeralRuntimeCatalogDataSeamTargetMapping {
                status: target_status,
                command_name: target.command_name.clone(),
                kind: target.kind,
                static_vmaddr: target.static_vmaddr,
                runtime_vmaddr,
                read_len,
                observed_live_bytes,
                static_segment_name: target.segment_name.clone(),
                static_segment_max_protection: target.segment_max_protection,
                static_segment_initial_protection: target.segment_initial_protection,
            });
        }

        FeralRuntimeCatalogDataSeamPlan {
            status,
            image_vmaddr_slide,
            target_mappings,
        }
    }

    #[cfg(target_os = "macos")]
    /// Build a runtime data-seam mapping plan by reading the currently mapped
    /// process image bytes at slid writable-data addresses.
    ///
    /// # Safety
    ///
    /// `image_vmaddr_slide` must belong to the current process image whose
    /// on-disk bytes were supplied in `bytes`. Passing a slide for another
    /// image, another process, or stale/unmapped data may read invalid memory.
    /// This function only reads and plans; it never patches process memory.
    pub unsafe fn feral_runtime_catalog_data_seam_plan_from_current_process(
        &self,
        bytes: &[u8],
        image_vmaddr_slide: i64,
    ) -> FeralRuntimeCatalogDataSeamPlan {
        self.feral_runtime_catalog_data_seam_plan_with_reader(
            bytes,
            image_vmaddr_slide,
            |vmaddr, len| {
                if vmaddr == 0 || len == 0 {
                    return None;
                }
                Some(unsafe {
                    std::slice::from_raw_parts(vmaddr as usize as *const u8, len).to_vec()
                })
            },
        )
    }

    pub fn feral_trampoline_plan(&self, bytes: &[u8]) -> FeralTrampolinePlan {
        let patch_plan = self.feral_dry_run_patch_plan(bytes);
        if patch_plan.status != FeralDryRunPatchPlanStatus::ReadyForDryRunOnly {
            return FeralTrampolinePlan {
                status: FeralTrampolinePlanStatus::IncompletePatchPlan,
                function_trampolines: Vec::new(),
            };
        }

        let mut function_trampolines = Vec::new();
        for patch in &patch_plan.function_patches {
            let Some(relocated_prologue_bytes) = bytes
                .get(patch.function_file_offset..patch.function_file_offset + patch.overwrite_len)
                .map(ToOwned::to_owned)
            else {
                return FeralTrampolinePlan {
                    status: FeralTrampolinePlanStatus::IncompletePatchPlan,
                    function_trampolines: Vec::new(),
                };
            };
            let Some(return_vmaddr) = patch.target_vmaddr.checked_add(patch.overwrite_len as u64)
            else {
                return FeralTrampolinePlan {
                    status: FeralTrampolinePlanStatus::IncompletePatchPlan,
                    function_trampolines: Vec::new(),
                };
            };
            let return_jump_bytes = x86_64_absolute_jump_bytes(return_vmaddr).to_vec();
            let mut trampoline_bytes = relocated_prologue_bytes.clone();
            trampoline_bytes.extend(&return_jump_bytes);
            let allocation = FeralTrampolineAllocationPlan {
                requested_size: trampoline_bytes.len(),
                page_aligned_size: host_page_aligned_len(trampoline_bytes.len()),
                protection_sequence: vec![
                    FeralTrampolineMemoryProtection::ReadWrite,
                    FeralTrampolineMemoryProtection::ReadExecute,
                ],
            };
            function_trampolines.push(FeralFunctionTrampolinePlan {
                target_vmaddr: patch.target_vmaddr,
                helper_kind: patch.helper_kind,
                function_file_offset: patch.function_file_offset,
                overwrite_len: patch.overwrite_len,
                relocated_instruction_count: patch.relocated_instruction_count,
                relocated_prologue_bytes,
                return_vmaddr,
                return_jump_bytes,
                trampoline_bytes,
                allocation,
            });
        }

        FeralTrampolinePlan {
            status: FeralTrampolinePlanStatus::ReadyForRuntimeShimResolution,
            function_trampolines,
        }
    }

    pub fn feral_runtime_address_mapping_plan_with_reader<F>(
        &self,
        bytes: &[u8],
        image_vmaddr_slide: i64,
        mut read_live_memory: F,
    ) -> FeralRuntimeAddressMappingPlan
    where
        F: FnMut(u64, usize) -> Option<Vec<u8>>,
    {
        let trampoline_plan = self.feral_trampoline_plan(bytes);
        if trampoline_plan.status != FeralTrampolinePlanStatus::ReadyForRuntimeShimResolution {
            return FeralRuntimeAddressMappingPlan {
                status: FeralRuntimeAddressMappingStatus::IncompleteTrampolinePlan,
                image_vmaddr_slide,
                function_mappings: Vec::new(),
            };
        }

        let mut status = FeralRuntimeAddressMappingStatus::ReadyForGuardedRuntimeInstall;
        let mut function_mappings = Vec::new();
        for trampoline in &trampoline_plan.function_trampolines {
            let Some(runtime_target_vmaddr) =
                apply_vmaddr_slide(trampoline.target_vmaddr, image_vmaddr_slide)
            else {
                return FeralRuntimeAddressMappingPlan {
                    status: FeralRuntimeAddressMappingStatus::InvalidImageSlide,
                    image_vmaddr_slide,
                    function_mappings: Vec::new(),
                };
            };
            let Some(runtime_return_vmaddr) =
                apply_vmaddr_slide(trampoline.return_vmaddr, image_vmaddr_slide)
            else {
                return FeralRuntimeAddressMappingPlan {
                    status: FeralRuntimeAddressMappingStatus::InvalidImageSlide,
                    image_vmaddr_slide,
                    function_mappings: Vec::new(),
                };
            };

            let expected_prologue_bytes = trampoline.relocated_prologue_bytes.clone();
            let observed_prologue_bytes =
                read_live_memory(runtime_target_vmaddr, trampoline.overwrite_len)
                    .filter(|bytes| bytes.len() == trampoline.overwrite_len)
                    .unwrap_or_default();
            let mapping_status = if observed_prologue_bytes.is_empty() {
                status = FeralRuntimeAddressMappingStatus::MissingLivePrologue;
                FeralRuntimeFunctionMappingStatus::MissingLivePrologue
            } else if observed_prologue_bytes != expected_prologue_bytes {
                if status == FeralRuntimeAddressMappingStatus::ReadyForGuardedRuntimeInstall {
                    status = FeralRuntimeAddressMappingStatus::LivePrologueMismatch;
                }
                FeralRuntimeFunctionMappingStatus::LivePrologueMismatch
            } else {
                FeralRuntimeFunctionMappingStatus::Ready
            };

            let mut runtime_trampoline_bytes = expected_prologue_bytes.clone();
            runtime_trampoline_bytes.extend(x86_64_absolute_jump_bytes(runtime_return_vmaddr));
            function_mappings.push(FeralRuntimeFunctionMapping {
                status: mapping_status,
                helper_kind: trampoline.helper_kind,
                function_file_offset: trampoline.function_file_offset,
                overwrite_len: trampoline.overwrite_len,
                static_target_vmaddr: trampoline.target_vmaddr,
                runtime_target_vmaddr,
                static_return_vmaddr: trampoline.return_vmaddr,
                runtime_return_vmaddr,
                expected_prologue_bytes,
                observed_prologue_bytes,
                runtime_trampoline_bytes,
            });
        }

        FeralRuntimeAddressMappingPlan {
            status,
            image_vmaddr_slide,
            function_mappings,
        }
    }

    #[cfg(target_os = "macos")]
    /// Build a runtime address-mapping plan by reading the currently mapped
    /// process image bytes at slid helper addresses.
    ///
    /// # Safety
    ///
    /// `image_vmaddr_slide` must belong to the current process image whose
    /// on-disk bytes were supplied in `bytes`. Passing a slide for another
    /// image, another process, or stale/unmapped code may read invalid memory.
    /// This function only reads and plans; it never patches process memory.
    pub unsafe fn feral_runtime_address_mapping_plan_from_current_process(
        &self,
        bytes: &[u8],
        image_vmaddr_slide: i64,
    ) -> FeralRuntimeAddressMappingPlan {
        self.feral_runtime_address_mapping_plan_with_reader(
            bytes,
            image_vmaddr_slide,
            |vmaddr, len| {
                if vmaddr == 0 || len == 0 {
                    return None;
                }
                Some(unsafe {
                    std::slice::from_raw_parts(vmaddr as usize as *const u8, len).to_vec()
                })
            },
        )
    }

    pub fn feral_noop_shim_harness_plan(
        &self,
        bytes: &[u8],
        shim_targets: &[FeralNoopShimTarget],
    ) -> FeralNoopShimHarnessPlan {
        let trampoline_plan = self.feral_trampoline_plan(bytes);
        if trampoline_plan.status != FeralTrampolinePlanStatus::ReadyForRuntimeShimResolution {
            return FeralNoopShimHarnessPlan {
                status: FeralNoopShimHarnessStatus::IncompleteTrampolinePlan,
                function_shims: Vec::new(),
            };
        }

        let mut function_shims = Vec::new();
        for trampoline in &trampoline_plan.function_trampolines {
            let Some(shim_vmaddr) = shim_targets
                .iter()
                .find(|target| target.helper_kind == trampoline.helper_kind)
                .map(|target| target.shim_vmaddr)
            else {
                return FeralNoopShimHarnessPlan {
                    status: FeralNoopShimHarnessStatus::MissingShimTarget,
                    function_shims: Vec::new(),
                };
            };
            function_shims.push(FeralNoopShimFunctionPlan {
                target_vmaddr: trampoline.target_vmaddr,
                helper_kind: trampoline.helper_kind,
                function_file_offset: trampoline.function_file_offset,
                overwrite_len: trampoline.overwrite_len,
                shim_vmaddr,
                patch_preview_bytes: nop_padded_absolute_jump(
                    shim_vmaddr,
                    trampoline.overwrite_len,
                ),
                trampoline_return_vmaddr: trampoline.return_vmaddr,
                trampoline_bytes: trampoline.trampoline_bytes.clone(),
            });
        }

        FeralNoopShimHarnessPlan {
            status: FeralNoopShimHarnessStatus::ReadyForNoopHarness,
            function_shims,
        }
    }

    pub fn feral_guarded_noop_install_plan(
        &self,
        bytes: &[u8],
        shim_targets: &[FeralNoopShimTarget],
        call_through_targets: &[FeralCallThroughTarget],
    ) -> FeralGuardedNoopInstallPlan {
        let noop_harness = self.feral_noop_shim_harness_plan(bytes, shim_targets);
        if noop_harness.status != FeralNoopShimHarnessStatus::ReadyForNoopHarness {
            return FeralGuardedNoopInstallPlan {
                status: FeralGuardedNoopInstallStatus::IncompleteNoopHarness,
                function_shims: Vec::new(),
            };
        }

        let mut function_shims = Vec::new();
        for shim in &noop_harness.function_shims {
            let Some(call_through_trampoline_vmaddr) = call_through_targets
                .iter()
                .find(|target| target.helper_kind == shim.helper_kind)
                .map(|target| target.trampoline_vmaddr)
                .filter(|vmaddr| *vmaddr != 0)
            else {
                return FeralGuardedNoopInstallPlan {
                    status: FeralGuardedNoopInstallStatus::MissingCallThroughTrampoline,
                    function_shims: Vec::new(),
                };
            };

            function_shims.push(FeralGuardedNoopFunctionPlan {
                target_vmaddr: shim.target_vmaddr,
                helper_kind: shim.helper_kind,
                function_file_offset: shim.function_file_offset,
                overwrite_len: shim.overwrite_len,
                shim_vmaddr: shim.shim_vmaddr,
                patch_preview_bytes: shim.patch_preview_bytes.clone(),
                call_through_trampoline_vmaddr,
                trampoline_return_vmaddr: shim.trampoline_return_vmaddr,
            });
        }

        FeralGuardedNoopInstallPlan {
            status: FeralGuardedNoopInstallStatus::ReadyForGuardedInstall,
            function_shims,
        }
    }

    fn anchor_present(&self, name: &str) -> bool {
        self.required_command_anchors
            .iter()
            .chain(self.optional_command_anchors.iter())
            .chain(self.structural_hook_anchors.iter())
            .any(|anchor| anchor.name == name && anchor.present)
    }

    fn classify_feral_helper_signature(
        &self,
        helper: &CandidateHelperFunction,
    ) -> Option<FeralHelperSignature> {
        let calls = self.relative_calls_to_target(helper.target_vmaddr);
        classify_console_table_helper(helper, &calls)
            .or_else(|| classify_command_registration_helper(helper, &calls))
    }

    fn relative_calls_to_target(&self, target_vmaddr: u64) -> Vec<&RelativeCall> {
        self.required_command_anchors
            .iter()
            .chain(self.optional_command_anchors.iter())
            .chain(self.structural_hook_anchors.iter())
            .flat_map(|anchor| &anchor.rip_relative_xrefs)
            .flat_map(|xref| &xref.nearby_relative_calls)
            .filter(|call| call.target_vmaddr == target_vmaddr)
            .collect()
    }
}

fn classify_command_registration_helper(
    helper: &CandidateHelperFunction,
    calls: &[&RelativeCall],
) -> Option<FeralHelperSignature> {
    // Source basis:
    // - Apple x86_64 calls use rdi/rsi/rdx as the first three integer/pointer
    //   arguments.
    // - The installed Feral command-registration helper callsites load the
    //   command name into rsi and a code/handler target into rdx, while the
    //   helper body saves rsi/rdx into callee-owned registers. This is still a
    //   shim contract plan, not a live patch.
    let command_name_argument_count = calls
        .iter()
        .filter(|call| {
            call.argument_setups.iter().any(|setup| {
                setup.argument_index == 2
                    && setup.register == "rsi"
                    && setup
                        .target_preview
                        .as_ref()
                        .is_some_and(|value| !value.is_empty())
            })
        })
        .count();
    let handler_argument_count = calls
        .iter()
        .filter(|call| {
            call.argument_setups.iter().any(|setup| {
                setup.argument_index == 3
                    && setup.register == "rdx"
                    && setup
                        .target_section
                        .as_deref()
                        .is_some_and(|section| section.contains("__TEXT,__text"))
            })
        })
        .count();
    let saves_command_name = helper
        .register_moves
        .iter()
        .any(|move_| move_.destination_register == "r15" && move_.source_register == "rsi");
    let saves_handler = helper
        .register_moves
        .iter()
        .any(|move_| move_.destination_register == "rbx" && move_.source_register == "rdx");

    if command_name_argument_count == 0
        || handler_argument_count == 0
        || !(saves_command_name || saves_handler)
    {
        return None;
    }

    let mut evidence = vec![
        FeralHelperSignatureEvidence::CallsiteCommandNameArgument {
            count: command_name_argument_count,
        },
        FeralHelperSignatureEvidence::CallsiteHandlerArgument {
            count: handler_argument_count,
        },
    ];
    if saves_command_name {
        evidence.push(FeralHelperSignatureEvidence::BodySavesCommandNameFromRsi);
    }
    if saves_handler {
        evidence.push(FeralHelperSignatureEvidence::BodySavesHandlerFromRdx);
    }

    let mut arguments = vec![
        FeralHelperArgumentRole {
            argument_index: 2,
            register: "rsi",
            role: FeralHelperArgumentRoleKind::CommandNameCString,
        },
        FeralHelperArgumentRole {
            argument_index: 3,
            register: "rdx",
            role: FeralHelperArgumentRoleKind::HandlerFunction,
        },
    ];
    if calls.iter().any(|call| {
        call.argument_setups
            .iter()
            .any(|setup| setup.argument_index == 1 && setup.register == "rdi")
    }) {
        arguments.insert(
            0,
            FeralHelperArgumentRole {
                argument_index: 1,
                register: "rdi",
                role: FeralHelperArgumentRoleKind::RegistrationContext,
            },
        );
    }

    Some(FeralHelperSignature {
        target_vmaddr: helper.target_vmaddr,
        kind: FeralHelperSignatureKind::CommandRegistration,
        confidence: if command_name_argument_count >= 3
            && handler_argument_count >= 3
            && saves_command_name
            && saves_handler
        {
            FeralHelperSignatureConfidence::High
        } else {
            FeralHelperSignatureConfidence::Medium
        },
        observed_call_sites: helper.observed_call_sites,
        arguments,
        evidence,
    })
}

fn classify_console_table_helper(
    helper: &CandidateHelperFunction,
    calls: &[&RelativeCall],
) -> Option<FeralHelperSignature> {
    // Source basis:
    // - Apple x86_64 argument order lets the scanner label rdi/rsi/rdx.
    // - The Feral console-table helper callsites build table entries before
    //   calling the helper, and the helper body reads fields from arg1/arg2.
    //   The plan identifies the shim contract but deliberately does not emit
    //   overwrite bytes or invoke any live patching.
    let table_entry_count = calls
        .iter()
        .filter(|call| call.table_entry_candidate.is_some())
        .count();
    let rdi_from_rbx_count = calls
        .iter()
        .filter(|call| {
            call.argument_setups.iter().any(|setup| {
                setup.argument_index == 1
                    && setup.register == "rdi"
                    && setup.source_register.as_deref() == Some("rbx")
            })
        })
        .count();
    let rsi_table_base_count = calls
        .iter()
        .filter(|call| {
            call.argument_setups.iter().any(|setup| {
                setup.argument_index == 2
                    && setup.register == "rsi"
                    && setup
                        .target_section
                        .as_deref()
                        .is_some_and(|section| section.contains("__DATA"))
            })
        })
        .count();
    let rdx_variant_count = calls
        .iter()
        .filter(|call| {
            call.argument_setups
                .iter()
                .any(|setup| setup.argument_index == 3 && setup.register == "rdx")
        })
        .count();
    let aliases_rbx_from_rdi = helper
        .register_moves
        .iter()
        .any(|move_| move_.destination_register == "rbx" && move_.source_register == "rdi");
    let reads_arg1_field = helper.memory_accesses.iter().any(|access| {
        access.access_kind == FunctionMemoryAccessKind::Read
            && access.argument_index == Some(1)
            && access.displacement == 0x0c
            && access.width_bits == 32
    });
    let reads_arg2_table = helper.memory_accesses.iter().any(|access| {
        access.access_kind == FunctionMemoryAccessKind::Read
            && access.argument_index == Some(2)
            && access.displacement == 0x08
            && access.width_bits == 64
    });

    if table_entry_count == 0
        || rdi_from_rbx_count == 0
        || !aliases_rbx_from_rdi
        || !reads_arg1_field
        || !reads_arg2_table
    {
        return None;
    }

    let mut evidence = vec![
        FeralHelperSignatureEvidence::CallsiteTableEntries {
            count: table_entry_count,
        },
        FeralHelperSignatureEvidence::CallsiteRdiFromRbx {
            count: rdi_from_rbx_count,
        },
        FeralHelperSignatureEvidence::CallsiteRsiTableBase {
            count: rsi_table_base_count,
        },
        FeralHelperSignatureEvidence::BodyAliasesRbxFromRdi,
        FeralHelperSignatureEvidence::BodyReadsArgumentField {
            argument_index: 1,
            displacement: 0x0c,
            width_bits: 32,
        },
        FeralHelperSignatureEvidence::BodyReadsArgumentField {
            argument_index: 2,
            displacement: 0x08,
            width_bits: 64,
        },
    ];
    evidence.retain(|evidence| {
        !matches!(
            evidence,
            FeralHelperSignatureEvidence::CallsiteRsiTableBase { count: 0 }
        )
    });

    let mut arguments = vec![
        FeralHelperArgumentRole {
            argument_index: 1,
            register: "rdi",
            role: FeralHelperArgumentRoleKind::ConsoleContext,
        },
        FeralHelperArgumentRole {
            argument_index: 2,
            register: "rsi",
            role: FeralHelperArgumentRoleKind::ConsoleTableBase,
        },
    ];
    if rdx_variant_count > 0 {
        arguments.push(FeralHelperArgumentRole {
            argument_index: 3,
            register: "rdx",
            role: FeralHelperArgumentRoleKind::ConsoleVariantPayload,
        });
    }

    Some(FeralHelperSignature {
        target_vmaddr: helper.target_vmaddr,
        kind: FeralHelperSignatureKind::ConsoleTableRegistration,
        confidence: if table_entry_count >= 3
            && rdi_from_rbx_count >= 3
            && rsi_table_base_count >= 3
        {
            FeralHelperSignatureConfidence::High
        } else {
            FeralHelperSignatureConfidence::Medium
        },
        observed_call_sites: helper.observed_call_sites,
        arguments,
        evidence,
    })
}

fn script_command_registration_from_call(
    call: &RelativeCall,
) -> Option<FeralScriptCommandRegistration> {
    let command_name = call
        .argument_setups
        .iter()
        .find(|setup| {
            setup.argument_index == 2
                && setup.register == "rsi"
                && setup
                    .target_preview
                    .as_ref()
                    .is_some_and(|value| !value.is_empty())
        })?
        .target_preview
        .clone()?;
    let handler_vmaddr = call
        .argument_setups
        .iter()
        .find(|setup| {
            setup.argument_index == 3
                && setup.register == "rdx"
                && setup
                    .target_section
                    .as_deref()
                    .is_some_and(|section| section.contains("__TEXT,__text"))
        })?
        .target_vmaddr?;
    let registration_context_vmaddr = call
        .argument_setups
        .iter()
        .find(|setup| setup.argument_index == 1 && setup.register == "rdi")
        .and_then(|setup| setup.target_vmaddr);

    Some(FeralScriptCommandRegistration {
        command_name,
        helper_target_vmaddr: call.target_vmaddr,
        call_site_vmaddr: call.call_vmaddr,
        registration_context_vmaddr,
        handler_vmaddr,
    })
}

fn console_command_table_entry_from_call(
    call: &RelativeCall,
) -> Option<FeralConsoleCommandTableEntry> {
    let table_entry = call.table_entry_candidate.as_ref()?;
    let command_name = table_entry
        .string_fields
        .iter()
        .find(|field| field.field_offset == 0)
        .map(|field| (field.field_offset, field.preview.clone()))?;
    let description = table_entry
        .string_fields
        .iter()
        .find(|field| field.field_offset == 8)
        .map(|field| (field.field_offset, field.preview.clone()));

    Some(FeralConsoleCommandTableEntry {
        command_name: command_name.1,
        description: description.as_ref().map(|(_, preview)| preview.clone()),
        helper_target_vmaddr: table_entry.helper_target_vmaddr,
        call_site_vmaddr: call.call_vmaddr,
        table_base_vmaddr: table_entry.entry_base_vmaddr,
        table_section: table_entry.entry_section.clone(),
        name_field_offset: Some(command_name.0),
        description_field_offset: description.map(|(field_offset, _)| field_offset),
        immediate_fields: table_entry.immediate_fields.clone(),
        register_fields: table_entry.register_fields.clone(),
    })
}

fn feral_eop_native_call_contracts() -> Vec<FeralEopNativeCallContract> {
    vec![
        FeralEopNativeCallContract {
            lua_path: "M2TWEOP.callConsole",
            backend_method: "GameBackend::call_console",
            native_entrypoint_kind: FeralNativeEntrypointKind::ConsoleCommand,
            upstream_source:
                "M2TWEOP Code/M2TWEOP library/luaPlugin.cpp:1014; types/gameHelpers.cpp:192-218; types/gameHelpers.h:39-51,598-600",
        },
        FeralEopNativeCallContract {
            lua_path: "M2TWEOP.scriptCommand",
            backend_method: "GameBackend::script_command",
            native_entrypoint_kind: FeralNativeEntrypointKind::ScriptCommand,
            upstream_source:
                "M2TWEOP Code/M2TWEOP library/luaPlugin.cpp:1335; types/gameHelpers.cpp:299-305; types/gameHelpers.h:606-607",
        },
        FeralEopNativeCallContract {
            lua_path: "M2TWEOP.setScriptCounter",
            backend_method: "GameBackend::script_command(set_event_counter)",
            native_entrypoint_kind: FeralNativeEntrypointKind::ScriptCommand,
            upstream_source:
                "M2TWEOP Code/M2TWEOP library/luaPlugin.cpp:1024; types/gameHelpers.cpp:248-264",
        },
    ]
}

fn native_api_dispatch_route_not_ready(
    status: FeralNativeApiDispatchRouteStatus,
    lua_path: &str,
    command_name: &str,
) -> FeralNativeApiDispatchRoute {
    FeralNativeApiDispatchRoute {
        status,
        lua_path: lua_path.to_owned(),
        command_name: command_name.to_owned(),
        native_entrypoint_kind: None,
        source_upstream: None,
        static_data_vmaddr: None,
        handler_vmaddr: None,
        helper_target_vmaddr: None,
    }
}

fn native_api_dispatch_route_for_contract(
    status: FeralNativeApiDispatchRouteStatus,
    contract: &FeralEopNativeCallContract,
    command_name: &str,
    static_data_vmaddr: Option<u64>,
    handler_vmaddr: Option<u64>,
    helper_target_vmaddr: Option<u64>,
) -> FeralNativeApiDispatchRoute {
    FeralNativeApiDispatchRoute {
        status,
        lua_path: contract.lua_path.to_owned(),
        command_name: command_name.to_owned(),
        native_entrypoint_kind: Some(contract.native_entrypoint_kind),
        source_upstream: Some(contract.upstream_source),
        static_data_vmaddr,
        handler_vmaddr,
        helper_target_vmaddr,
    }
}

fn runtime_native_api_dispatch_route_from_static(
    status: FeralRuntimeNativeApiDispatchRouteStatus,
    static_route: &FeralNativeApiDispatchRoute,
    runtime_data_vmaddr: Option<u64>,
    handler_runtime_vmaddr: Option<u64>,
    helper_runtime_vmaddr: Option<u64>,
    observed_data_bytes: Vec<u8>,
) -> FeralRuntimeNativeApiDispatchRoute {
    FeralRuntimeNativeApiDispatchRoute {
        status,
        lua_path: static_route.lua_path.clone(),
        command_name: static_route.command_name.clone(),
        native_entrypoint_kind: static_route.native_entrypoint_kind,
        source_upstream: static_route.source_upstream,
        static_data_vmaddr: static_route.static_data_vmaddr,
        runtime_data_vmaddr,
        handler_runtime_vmaddr,
        helper_runtime_vmaddr,
        observed_data_bytes,
    }
}

fn apply_vmaddr_slide_opt(vmaddr: Option<u64>, slide: i64) -> Option<Option<u64>> {
    match vmaddr {
        Some(vmaddr) => apply_vmaddr_slide(vmaddr, slide).map(Some),
        None => Some(None),
    }
}

fn script_command_dispatch_layout(
    registration: &FeralScriptCommandRegistration,
    data_seams: &BTreeMap<(&str, FeralCatalogDataSeamTargetKind), &FeralCatalogDataSeamTarget>,
) -> FeralScriptCommandDispatchLayout {
    let data_seam = registration.registration_context_vmaddr.and_then(|_| {
        data_seams.get(&(
            registration.command_name.as_str(),
            FeralCatalogDataSeamTargetKind::ScriptRegistrationContext,
        ))
    });
    let registration_context_writable = data_seam.is_some_and(|target| {
        target.status == FeralCatalogDataSeamTargetStatus::WritableDataSegment
    });
    let status = if registration.registration_context_vmaddr.is_none() {
        FeralScriptCommandDispatchLayoutStatus::MissingRegistrationContext
    } else if registration_context_writable {
        FeralScriptCommandDispatchLayoutStatus::ReadyForBackendRoutingDesign
    } else {
        FeralScriptCommandDispatchLayoutStatus::DataSeamNotWritable
    };

    FeralScriptCommandDispatchLayout {
        status,
        command_name: registration.command_name.clone(),
        helper_target_vmaddr: registration.helper_target_vmaddr,
        call_site_vmaddr: registration.call_site_vmaddr,
        registration_context_vmaddr: registration.registration_context_vmaddr,
        registration_context_segment: data_seam.and_then(|target| target.segment_name.clone()),
        registration_context_writable,
        handler_vmaddr: registration.handler_vmaddr,
        source_contract_lua_paths: script_command_source_contract_paths(&registration.command_name),
    }
}

fn script_command_source_contract_paths(command_name: &str) -> Vec<&'static str> {
    if command_name == "set_event_counter" {
        vec!["M2TWEOP.scriptCommand", "M2TWEOP.setScriptCounter"]
    } else {
        vec!["M2TWEOP.scriptCommand"]
    }
}

fn console_command_dispatch_layout(
    entry: &FeralConsoleCommandTableEntry,
    data_seams: &BTreeMap<(&str, FeralCatalogDataSeamTargetKind), &FeralCatalogDataSeamTarget>,
) -> FeralConsoleCommandDispatchLayout {
    let data_seam = data_seams.get(&(
        entry.command_name.as_str(),
        FeralCatalogDataSeamTargetKind::ConsoleTableBase,
    ));
    let table_base_writable = data_seam.is_some_and(|target| {
        target.status == FeralCatalogDataSeamTargetStatus::WritableDataSegment
    });
    let status = if entry.name_field_offset.is_none() {
        FeralConsoleCommandDispatchLayoutStatus::MissingNameField
    } else if table_base_writable {
        FeralConsoleCommandDispatchLayoutStatus::ReadyForBackendRoutingDesign
    } else {
        FeralConsoleCommandDispatchLayoutStatus::DataSeamNotWritable
    };

    FeralConsoleCommandDispatchLayout {
        status,
        command_name: entry.command_name.clone(),
        description: entry.description.clone(),
        helper_target_vmaddr: entry.helper_target_vmaddr,
        call_site_vmaddr: entry.call_site_vmaddr,
        table_base_vmaddr: entry.table_base_vmaddr,
        table_section: entry.table_section.clone(),
        table_base_writable,
        name_field_offset: entry.name_field_offset,
        description_field_offset: entry.description_field_offset,
        immediate_field_offsets: entry
            .immediate_fields
            .iter()
            .map(|field| field.field_offset)
            .collect(),
        register_field_offsets: entry
            .register_fields
            .iter()
            .map(|field| field.field_offset)
            .collect(),
        source_contract_lua_paths: vec!["M2TWEOP.callConsole"],
    }
}

fn script_command_handler_abi(
    bytes: &[u8],
    sections: &[MachOSection],
    function_starts: &[u64],
    layout: &FeralScriptCommandDispatchLayout,
) -> FeralScriptCommandHandlerAbi {
    let scan = function_abi_scan_window_at_vmaddr(
        bytes,
        sections,
        function_starts,
        layout.handler_vmaddr,
        SCRIPT_HANDLER_ABI_SCAN_BYTES,
    );
    let parser_argument_move = scan
        .as_ref()
        .and_then(|scan| first_parser_argument_save(&scan.register_moves));
    let relative_call_count = scan
        .as_ref()
        .map(|scan| scan.relative_calls.len())
        .unwrap_or_default();
    let status =
        if layout.status != FeralScriptCommandDispatchLayoutStatus::ReadyForBackendRoutingDesign {
            FeralScriptCommandHandlerAbiStatus::DispatchLayoutNotReady
        } else if scan.is_none() {
            FeralScriptCommandHandlerAbiStatus::MissingHandlerBody
        } else if parser_argument_move.is_none() {
            FeralScriptCommandHandlerAbiStatus::MissingParserArgumentEvidence
        } else if relative_call_count == 0 {
            FeralScriptCommandHandlerAbiStatus::MissingNativeCallEvidence
        } else {
            FeralScriptCommandHandlerAbiStatus::ReadyForGuardedParserExecutorDesign
        };

    FeralScriptCommandHandlerAbi {
        status,
        command_name: layout.command_name.clone(),
        handler_vmaddr: layout.handler_vmaddr,
        function_file_offset: scan.as_ref().map(|scan| scan.function_file_offset),
        function_scan_len: scan.as_ref().map(|scan| scan.function_scan_len),
        parser_argument_register: parser_argument_move
            .as_ref()
            .map(|(_, source_register)| source_register.clone()),
        parser_argument_saved_register: parser_argument_move
            .as_ref()
            .map(|(destination_register, _)| destination_register.clone()),
        relative_call_count,
        source_contract_lua_paths: layout.source_contract_lua_paths.clone(),
    }
}

fn first_parser_argument_save(register_moves: &[FunctionRegisterMove]) -> Option<(String, String)> {
    // The installed Feral x86_64 handlers use the SysV first argument register
    // (`rdi`) for the fake text parser object. Preserve only this narrow ABI
    // evidence; do not infer a full executor ABI from unrelated register moves.
    register_moves.iter().find_map(|register_move| {
        if register_move.source_register == "rdi" && register_move.destination_register != "rdi" {
            Some((
                register_move.destination_register.clone(),
                register_move.source_register.clone(),
            ))
        } else {
            None
        }
    })
}

fn console_dispatcher_abi(
    probe: &MacOsHookProbe,
    layout_plan: &FeralDispatchDataLayoutPlan,
) -> FeralConsoleDispatcherAbi {
    let Some(layout) = layout_plan.console_commands.first() else {
        return FeralConsoleDispatcherAbi {
            status: FeralConsoleDispatcherAbiStatus::MissingConsoleLayout,
            registration_helper_vmaddr: None,
            registration_helper_argument_reads: 0,
            registration_helper_relative_call_count: 0,
            evidence: "no console command layout was discovered".to_owned(),
        };
    };
    let registration_helper_vmaddr = Some(layout.helper_target_vmaddr);
    let Some(helper) = probe
        .candidate_helper_functions
        .iter()
        .find(|helper| helper.target_vmaddr == layout.helper_target_vmaddr)
    else {
        return FeralConsoleDispatcherAbi {
            status: FeralConsoleDispatcherAbiStatus::MissingRegistrationHelperEvidence,
            registration_helper_vmaddr,
            registration_helper_argument_reads: 0,
            registration_helper_relative_call_count: 0,
            evidence: "console helper was not present in candidate helper evidence".to_owned(),
        };
    };

    let registration_helper_argument_reads = helper
        .memory_accesses
        .iter()
        .filter(|access| {
            access.access_kind == FunctionMemoryAccessKind::Read
                && matches!(access.argument_index, Some(1 | 2))
        })
        .count();
    let reads_console_context_size = helper.memory_accesses.iter().any(|access| {
        access.access_kind == FunctionMemoryAccessKind::Read
            && access.argument_index == Some(1)
            && access.displacement == 0x0c
            && access.width_bits == 32
    });
    let reads_table_entry_name = helper.memory_accesses.iter().any(|access| {
        access.access_kind == FunctionMemoryAccessKind::Read
            && access.argument_index == Some(2)
            && access.displacement == 0x08
            && access.width_bits == 64
    });
    let status = if reads_console_context_size && reads_table_entry_name {
        FeralConsoleDispatcherAbiStatus::RegistrationHelperOnlyDispatcherUnresolved
    } else {
        FeralConsoleDispatcherAbiStatus::MissingRegistrationHelperEvidence
    };
    let evidence = if status
        == FeralConsoleDispatcherAbiStatus::RegistrationHelperOnlyDispatcherUnresolved
    {
        "helper reads console context size and table-entry name; this identifies registration/table insertion, not a console command executor".to_owned()
    } else {
        "helper lacks the expected registration/table-insertion reads".to_owned()
    };

    FeralConsoleDispatcherAbi {
        status,
        registration_helper_vmaddr,
        registration_helper_argument_reads,
        registration_helper_relative_call_count: helper.relative_calls.len(),
        evidence,
    }
}

fn script_command_object_factory_abi_not_ready(
    status: FeralScriptCommandObjectFactoryAbiStatus,
    command_name: &str,
    handler_vmaddr: Option<u64>,
    source_contract_lua_paths: Vec<&'static str>,
) -> FeralScriptCommandObjectFactoryAbi {
    FeralScriptCommandObjectFactoryAbi {
        status,
        command_name: command_name.to_owned(),
        handler_vmaddr,
        allocation_size_bytes: None,
        allocation_helper_vmaddr: None,
        object_register: None,
        constructor_helper_vmaddr: None,
        vtable_field_offset: None,
        parsed_value_field_offset: None,
        return_register: None,
        source_contract_lua_paths,
    }
}

fn script_command_object_factory_abi_from_scan(
    bytes: &[u8],
    layout: &FeralScriptCommandDispatchLayout,
    handler_abi: &FeralScriptCommandHandlerAbi,
    scan: &FunctionAbiScanWindow,
) -> FeralScriptCommandObjectFactoryAbi {
    let allocation_size_bytes =
        first_mov_edi_immediate(bytes, scan.function_file_offset, scan.function_scan_end());
    let allocation_helper_vmaddr = allocation_size_bytes.and_then(|(_, allocation_offset)| {
        first_relative_call_target_after_offset_within(
            bytes,
            &scan.code_section,
            allocation_offset,
            0x10,
        )
    });
    let object_register = allocation_size_bytes.and_then(|(_, allocation_offset)| {
        first_object_register_after_allocation(&scan.register_moves, allocation_offset)
    });
    let constructor_helper_vmaddr = object_register.as_ref().and_then(|object_register| {
        constructor_call_for_object_and_parser(
            &scan.relative_calls,
            &scan.register_moves,
            object_register,
            handler_abi.parser_argument_saved_register.as_deref(),
        )
    });
    let raw_memory_accesses = raw_memory_accesses_in_function(
        bytes,
        &scan.code_section,
        scan.function_file_offset,
        scan.function_scan_end(),
    );
    let vtable_field_offset = object_register.as_ref().and_then(|object_register| {
        raw_memory_accesses.iter().find_map(|access| {
            if access.access_kind == FunctionMemoryAccessKind::Write
                && access.base_register == *object_register
                && access.value_register == "rax"
                && access.width_bits == 64
            {
                Some(access.displacement)
            } else {
                None
            }
        })
    });
    let parsed_value_field_offset = object_register.as_ref().and_then(|object_register| {
        raw_memory_accesses.iter().find_map(|access| {
            if access.access_kind == FunctionMemoryAccessKind::Write
                && access.base_register == *object_register
                && access.width_bits == 32
                && access.displacement > 0
            {
                Some(access.displacement)
            } else {
                None
            }
        })
    });
    let return_register = object_register.as_ref().and_then(|object_register| {
        scan.register_moves.iter().find_map(|register_move| {
            if register_move.destination_register == "rax"
                && register_move.source_register == *object_register
            {
                Some(register_move.destination_register.clone())
            } else {
                None
            }
        })
    });

    let status = if allocation_size_bytes.is_none() {
        FeralScriptCommandObjectFactoryAbiStatus::MissingAllocationEvidence
    } else if allocation_helper_vmaddr.is_none() {
        FeralScriptCommandObjectFactoryAbiStatus::MissingAllocationHelperEvidence
    } else if object_register.is_none() {
        FeralScriptCommandObjectFactoryAbiStatus::MissingObjectRegisterEvidence
    } else if constructor_helper_vmaddr.is_none() {
        FeralScriptCommandObjectFactoryAbiStatus::MissingConstructorCallEvidence
    } else if vtable_field_offset.is_none() {
        FeralScriptCommandObjectFactoryAbiStatus::MissingVtableWriteEvidence
    } else if parsed_value_field_offset.is_none() {
        FeralScriptCommandObjectFactoryAbiStatus::MissingParsedValueWriteEvidence
    } else if return_register.is_none() {
        FeralScriptCommandObjectFactoryAbiStatus::MissingReturnObjectEvidence
    } else {
        FeralScriptCommandObjectFactoryAbiStatus::ReadyForGuardedObjectFactoryDesign
    };

    FeralScriptCommandObjectFactoryAbi {
        status,
        command_name: layout.command_name.clone(),
        handler_vmaddr: Some(layout.handler_vmaddr),
        allocation_size_bytes: allocation_size_bytes.map(|(size, _)| size),
        allocation_helper_vmaddr,
        object_register,
        constructor_helper_vmaddr,
        vtable_field_offset,
        parsed_value_field_offset,
        return_register,
        source_contract_lua_paths: layout.source_contract_lua_paths.clone(),
    }
}

impl FunctionAbiScanWindow {
    fn function_scan_end(&self) -> usize {
        self.function_file_offset + self.function_scan_len
    }
}

impl FeralScriptCommandRegistryAbiPlan {
    pub fn with_runtime_reader<F>(
        &self,
        image_vmaddr_slide: i64,
        mut read_live_memory: F,
    ) -> FeralRuntimeScriptCommandRegistryPlan
    where
        F: FnMut(u64, usize) -> Option<Vec<u8>>,
    {
        if self.status != FeralScriptCommandRegistryAbiStatus::ReadyForLiveRegistryLookupDesign {
            return runtime_script_command_registry_plan_from_static(
                FeralRuntimeScriptCommandRegistryStatus::StaticRegistryAbiNotReady,
                self,
                image_vmaddr_slide,
                None,
                None,
                None,
                None,
            );
        }
        let Some(runtime_global_registry_pointer_vmaddr) =
            apply_vmaddr_slide_opt(self.global_registry_pointer_vmaddr, image_vmaddr_slide)
                .flatten()
        else {
            return runtime_script_command_registry_plan_from_static(
                FeralRuntimeScriptCommandRegistryStatus::InvalidImageSlide,
                self,
                image_vmaddr_slide,
                None,
                None,
                None,
                None,
            );
        };
        let Some(runtime_registration_context_vmaddr) =
            apply_vmaddr_slide_opt(self.registration_context_vmaddr, image_vmaddr_slide).flatten()
        else {
            return runtime_script_command_registry_plan_from_static(
                FeralRuntimeScriptCommandRegistryStatus::InvalidImageSlide,
                self,
                image_vmaddr_slide,
                Some(runtime_global_registry_pointer_vmaddr),
                None,
                None,
                None,
            );
        };
        let Some(runtime_handler_factory_vmaddr) =
            apply_vmaddr_slide_opt(self.handler_factory_vmaddr, image_vmaddr_slide).flatten()
        else {
            return runtime_script_command_registry_plan_from_static(
                FeralRuntimeScriptCommandRegistryStatus::InvalidImageSlide,
                self,
                image_vmaddr_slide,
                Some(runtime_global_registry_pointer_vmaddr),
                Some(runtime_registration_context_vmaddr),
                None,
                None,
            );
        };
        let Some(bytes) = read_live_memory(runtime_global_registry_pointer_vmaddr, 8) else {
            return runtime_script_command_registry_plan_from_static(
                FeralRuntimeScriptCommandRegistryStatus::MissingLiveGlobalRegistryPointerBytes,
                self,
                image_vmaddr_slide,
                Some(runtime_global_registry_pointer_vmaddr),
                Some(runtime_registration_context_vmaddr),
                Some(runtime_handler_factory_vmaddr),
                None,
            );
        };
        let Some(observed_live_registry_vmaddr) = read_u64_le(&bytes, 0) else {
            return runtime_script_command_registry_plan_from_static(
                FeralRuntimeScriptCommandRegistryStatus::MissingLiveGlobalRegistryPointerBytes,
                self,
                image_vmaddr_slide,
                Some(runtime_global_registry_pointer_vmaddr),
                Some(runtime_registration_context_vmaddr),
                Some(runtime_handler_factory_vmaddr),
                None,
            );
        };
        if observed_live_registry_vmaddr == 0 {
            return runtime_script_command_registry_plan_from_static(
                FeralRuntimeScriptCommandRegistryStatus::EmptyLiveGlobalRegistryPointer,
                self,
                image_vmaddr_slide,
                Some(runtime_global_registry_pointer_vmaddr),
                Some(runtime_registration_context_vmaddr),
                Some(runtime_handler_factory_vmaddr),
                Some(observed_live_registry_vmaddr),
            );
        }

        runtime_script_command_registry_plan_from_static(
            FeralRuntimeScriptCommandRegistryStatus::ReadyForGuardedRegistryLookup,
            self,
            image_vmaddr_slide,
            Some(runtime_global_registry_pointer_vmaddr),
            Some(runtime_registration_context_vmaddr),
            Some(runtime_handler_factory_vmaddr),
            Some(observed_live_registry_vmaddr),
        )
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct RuntimeScriptCommandRegistryLookupEvidence {
    live_registry_vmaddr: Option<u64>,
    runtime_entries_vmaddr: Option<u64>,
    registry_capacity: Option<usize>,
    matched_entry_index: Option<usize>,
    runtime_entry_vmaddr: Option<u64>,
    runtime_script_class_vmaddr: Option<u64>,
    observed_pair: Option<(u64, u64)>,
    expected_class_pointer_vmaddr: Option<u64>,
}

impl FeralRuntimeScriptCommandRegistryPlan {
    pub fn lookup_command_class_with_reader<F>(
        &self,
        mut read_live_memory: F,
    ) -> FeralRuntimeScriptCommandRegistryLookupPlan
    where
        F: FnMut(u64, usize) -> Option<Vec<u8>>,
    {
        let mut evidence = RuntimeScriptCommandRegistryLookupEvidence::default();
        if self.status != FeralRuntimeScriptCommandRegistryStatus::ReadyForGuardedRegistryLookup {
            return runtime_script_command_registry_lookup_plan(
                FeralRuntimeScriptCommandRegistryLookupStatus::RuntimeRegistryPlanNotReady,
                self,
                evidence,
            );
        }
        let Some(live_registry_vmaddr) = self.observed_live_registry_vmaddr else {
            return runtime_script_command_registry_lookup_plan(
                FeralRuntimeScriptCommandRegistryLookupStatus::RuntimeRegistryPlanNotReady,
                self,
                evidence,
            );
        };
        evidence.live_registry_vmaddr = Some(live_registry_vmaddr);

        let Some(header) = read_live_memory(live_registry_vmaddr, SCRIPT_REGISTRY_HEADER_BYTES)
        else {
            return runtime_script_command_registry_lookup_plan(
                FeralRuntimeScriptCommandRegistryLookupStatus::MissingRegistryHeaderBytes,
                self,
                evidence,
            );
        };
        if header.len() < SCRIPT_REGISTRY_HEADER_BYTES {
            return runtime_script_command_registry_lookup_plan(
                FeralRuntimeScriptCommandRegistryLookupStatus::MissingRegistryHeaderBytes,
                self,
                evidence,
            );
        }

        let capacity = read_u32_le(&header, SCRIPT_REGISTRY_CAPACITY_OFFSET).unwrap_or_default();
        let capacity = capacity as usize;
        evidence.registry_capacity = Some(capacity);
        if capacity == 0 || capacity > MAX_SCRIPT_REGISTRY_ENTRIES {
            return runtime_script_command_registry_lookup_plan(
                FeralRuntimeScriptCommandRegistryLookupStatus::InvalidRegistryCapacity,
                self,
                evidence,
            );
        }

        let runtime_entries_vmaddr =
            read_u64_le(&header, SCRIPT_REGISTRY_ENTRIES_POINTER_OFFSET).unwrap_or_default();
        if runtime_entries_vmaddr == 0 {
            return runtime_script_command_registry_lookup_plan(
                FeralRuntimeScriptCommandRegistryLookupStatus::MissingRegistryEntriesPointer,
                self,
                evidence,
            );
        }
        evidence.runtime_entries_vmaddr = Some(runtime_entries_vmaddr);

        for entry_index in 0..capacity {
            let Some(entry_offset) = entry_index
                .checked_mul(SCRIPT_REGISTRY_ENTRY_STRIDE_BYTES)
                .and_then(|offset| u64::try_from(offset).ok())
            else {
                return runtime_script_command_registry_lookup_plan(
                    FeralRuntimeScriptCommandRegistryLookupStatus::InvalidRegistryCapacity,
                    self,
                    evidence,
                );
            };
            let Some(entry_vmaddr) = runtime_entries_vmaddr.checked_add(entry_offset) else {
                return runtime_script_command_registry_lookup_plan(
                    FeralRuntimeScriptCommandRegistryLookupStatus::InvalidRegistryCapacity,
                    self,
                    evidence,
                );
            };

            let mut entry_evidence = evidence;
            entry_evidence.matched_entry_index = Some(entry_index);
            entry_evidence.runtime_entry_vmaddr = Some(entry_vmaddr);
            let Some(entry) = read_live_memory(entry_vmaddr, SCRIPT_REGISTRY_ENTRY_STRIDE_BYTES)
            else {
                return runtime_script_command_registry_lookup_plan(
                    FeralRuntimeScriptCommandRegistryLookupStatus::MissingRegistryEntryBytes,
                    self,
                    entry_evidence,
                );
            };
            if entry.len() < SCRIPT_REGISTRY_ENTRY_STRIDE_BYTES {
                return runtime_script_command_registry_lookup_plan(
                    FeralRuntimeScriptCommandRegistryLookupStatus::MissingRegistryEntryBytes,
                    self,
                    entry_evidence,
                );
            }

            let key_vmaddr =
                read_u64_le(&entry, SCRIPT_REGISTRY_ENTRY_NAME_OFFSET).unwrap_or_default();
            if key_vmaddr == 0 {
                continue;
            }
            let Some(command_name) = read_live_c_string(
                &mut read_live_memory,
                key_vmaddr,
                MAX_SCRIPT_COMMAND_NAME_BYTES,
            ) else {
                return runtime_script_command_registry_lookup_plan(
                    FeralRuntimeScriptCommandRegistryLookupStatus::MissingCommandNameBytes,
                    self,
                    entry_evidence,
                );
            };
            if command_name != self.command_name {
                continue;
            }

            let observed_class_pointer_vmaddr =
                read_u64_le(&entry, SCRIPT_REGISTRY_ENTRY_CLASS_POINTER_OFFSET).unwrap_or_default();
            let observed_handler_factory_vmaddr =
                read_u64_le(&entry, SCRIPT_REGISTRY_ENTRY_HANDLER_FACTORY_OFFSET)
                    .unwrap_or_default();
            entry_evidence.runtime_script_class_vmaddr =
                entry_vmaddr.checked_add(SCRIPT_REGISTRY_ENTRY_CLASS_POINTER_OFFSET as u64);
            entry_evidence.observed_pair = Some((
                observed_class_pointer_vmaddr,
                observed_handler_factory_vmaddr,
            ));

            // Source basis: upstream `gameHelpers::scriptCommand` uses the
            // `getScriptCommandByName(command)` result as the script-class
            // object, copies `*scriptClass` into `fakeText->classPointer`, then
            // calls the factory at `scriptClass + 4` (types/gameHelpers.cpp:
            // 488-529). The Feral registration-context seam is useful
            // diagnostic evidence, but live runtime-checks show it can remain
            // zero after the registry entry is ready. Do not require that seam
            // to mirror the class pointer before declaring parser construction
            // ready.
            if let Some(runtime_registration_context_vmaddr) =
                self.runtime_registration_context_vmaddr
            {
                if let Some(registration_context_bytes) =
                    read_live_memory(runtime_registration_context_vmaddr, 8)
                {
                    entry_evidence.expected_class_pointer_vmaddr =
                        read_u64_le(&registration_context_bytes, 0);
                }
            }

            let status = if observed_class_pointer_vmaddr == 0 {
                FeralRuntimeScriptCommandRegistryLookupStatus::EmptyClassPointer
            } else if observed_handler_factory_vmaddr == 0 {
                FeralRuntimeScriptCommandRegistryLookupStatus::EmptyHandlerFactory
            } else if self.runtime_handler_factory_vmaddr != Some(observed_handler_factory_vmaddr) {
                FeralRuntimeScriptCommandRegistryLookupStatus::HandlerFactoryMismatch
            } else {
                FeralRuntimeScriptCommandRegistryLookupStatus::ReadyForParserClassPointer
            };

            return runtime_script_command_registry_lookup_plan(status, self, entry_evidence);
        }

        runtime_script_command_registry_lookup_plan(
            FeralRuntimeScriptCommandRegistryLookupStatus::CommandNotFound,
            self,
            evidence,
        )
    }
}

#[derive(Debug, Clone, Default)]
struct ScriptParserInputConstructionEvidence {
    text_buffer_vmaddr: Option<u64>,
    unicode_pointer_pointer_vmaddr: Option<u64>,
    end_string_vmaddr: Option<u64>,
    parser_input_bytes: Vec<u8>,
}

#[derive(Debug, Clone, Default)]
struct ScriptCommandInvocationAllocationEvidence {
    total_allocation_bytes: Option<usize>,
    text_buffer_vmaddr: Option<u64>,
    unicode_pointer_pointer_vmaddr: Option<u64>,
    unicode_string_object_vmaddr: Option<u64>,
    parser_input_vmaddr: Option<u64>,
    end_string_vmaddr: Option<u64>,
    class_pointer_vmaddr: Option<u64>,
    script_class_vmaddr: Option<u64>,
    handler_factory_vmaddr: Option<u64>,
    unicode_string_status: Option<FeralScriptParserUnicodeStringConstructionStatus>,
    parser_input_status: Option<FeralScriptParserInputConstructionStatus>,
    allocations: Vec<FeralScriptCommandInvocationAllocation>,
}

impl FeralScriptParserUnicodeStringAbi {
    pub fn lua_command_construction_plan(
        &self,
        unicode_pointer_pointer_vmaddr: Option<u64>,
        unicode_string_object_vmaddr: Option<u64>,
    ) -> FeralScriptParserUnicodeStringConstructionPlan {
        if self.status
            != FeralScriptParserUnicodeStringAbiStatus::ReadyForGuardedUnicodeStringReaderDesign
        {
            return script_parser_unicode_string_construction_plan_with_status(
                FeralScriptParserUnicodeStringConstructionStatus::UnicodeStringAbiNotReady,
                self,
                unicode_pointer_pointer_vmaddr,
                unicode_string_object_vmaddr,
                Vec::new(),
                Vec::new(),
            );
        }

        let Some(pointer_pointer_vmaddr) = unicode_pointer_pointer_vmaddr else {
            return script_parser_unicode_string_construction_plan_with_status(
                FeralScriptParserUnicodeStringConstructionStatus::MissingPointerPointerAddress,
                self,
                unicode_pointer_pointer_vmaddr,
                unicode_string_object_vmaddr,
                Vec::new(),
                Vec::new(),
            );
        };
        if pointer_pointer_vmaddr == 0 {
            return script_parser_unicode_string_construction_plan_with_status(
                FeralScriptParserUnicodeStringConstructionStatus::MissingPointerPointerAddress,
                self,
                unicode_pointer_pointer_vmaddr,
                unicode_string_object_vmaddr,
                Vec::new(),
                Vec::new(),
            );
        }

        let Some(object_vmaddr) = unicode_string_object_vmaddr else {
            return script_parser_unicode_string_construction_plan_with_status(
                FeralScriptParserUnicodeStringConstructionStatus::MissingStringObjectAddress,
                self,
                unicode_pointer_pointer_vmaddr,
                unicode_string_object_vmaddr,
                Vec::new(),
                Vec::new(),
            );
        };
        if object_vmaddr == 0 {
            return script_parser_unicode_string_construction_plan_with_status(
                FeralScriptParserUnicodeStringConstructionStatus::MissingStringObjectAddress,
                self,
                unicode_pointer_pointer_vmaddr,
                unicode_string_object_vmaddr,
                Vec::new(),
                Vec::new(),
            );
        }

        let code_units = FERAL_SCRIPT_LUA_COMMAND_PATH
            .encode_utf16()
            .collect::<Vec<_>>();
        let Some(length) = u16::try_from(code_units.len()).ok() else {
            return script_parser_unicode_string_construction_plan_with_status(
                FeralScriptParserUnicodeStringConstructionStatus::StringTooLong,
                self,
                unicode_pointer_pointer_vmaddr,
                unicode_string_object_vmaddr,
                Vec::new(),
                Vec::new(),
            );
        };

        let allocation_size_bytes = source_projected_unicode_allocation_size_bytes(
            FERAL_SCRIPT_LUA_COMMAND_PATH,
            code_units.len(),
        );
        let mut pointer_pointer_bytes = vec![0; 8];
        let mut unicode_string_object_bytes = vec![0; allocation_size_bytes];
        let mut writes_succeeded = write_u64_le(&mut pointer_pointer_bytes, 0, object_vmaddr)
            && write_u16_le(
                &mut unicode_string_object_bytes,
                FERAL_INLINE_UNICODE_REFCOUNT_OFFSET,
                1,
            )
            && write_u16_le(
                &mut unicode_string_object_bytes,
                FERAL_INLINE_UNICODE_LENGTH_OFFSET,
                length,
            )
            && write_u16_le(
                &mut unicode_string_object_bytes,
                FERAL_INLINE_UNICODE_CAPACITY_OFFSET,
                length,
            );
        for (index, code_unit) in code_units.iter().copied().enumerate() {
            writes_succeeded &= write_u16_le(
                &mut unicode_string_object_bytes,
                FERAL_INLINE_UNICODE_BUFFER_OFFSET + (index * 2),
                code_unit,
            );
        }
        writes_succeeded &= write_u16_le(
            &mut unicode_string_object_bytes,
            FERAL_INLINE_UNICODE_BUFFER_OFFSET + (code_units.len() * 2),
            0,
        );

        let status = if writes_succeeded {
            FeralScriptParserUnicodeStringConstructionStatus::ReadyForGuardedUnicodeStringAllocation
        } else {
            FeralScriptParserUnicodeStringConstructionStatus::StringTooLong
        };

        script_parser_unicode_string_construction_plan_with_status(
            status,
            self,
            unicode_pointer_pointer_vmaddr,
            unicode_string_object_vmaddr,
            pointer_pointer_bytes,
            unicode_string_object_bytes,
        )
    }
}

impl FeralScriptCommandInvocationMemoryReservationPlan {
    pub fn from_object_factory_abi(
        object_abi: &FeralScriptCommandObjectFactoryAbi,
        image_vmaddr_slide: i64,
        allocation_size_bytes: Option<usize>,
    ) -> Self {
        if object_abi.status
            != FeralScriptCommandObjectFactoryAbiStatus::ReadyForGuardedObjectFactoryDesign
        {
            return script_command_invocation_memory_reservation_plan_with_status(
                FeralScriptCommandInvocationMemoryReservationStatus::ObjectFactoryAbiNotReady,
                object_abi,
                image_vmaddr_slide,
                None,
                allocation_size_bytes,
            );
        }

        let Some(static_allocation_helper_vmaddr) = object_abi.allocation_helper_vmaddr else {
            return script_command_invocation_memory_reservation_plan_with_status(
                FeralScriptCommandInvocationMemoryReservationStatus::MissingAllocationHelper,
                object_abi,
                image_vmaddr_slide,
                None,
                allocation_size_bytes,
            );
        };
        if static_allocation_helper_vmaddr == 0 {
            return script_command_invocation_memory_reservation_plan_with_status(
                FeralScriptCommandInvocationMemoryReservationStatus::MissingAllocationHelper,
                object_abi,
                image_vmaddr_slide,
                None,
                allocation_size_bytes,
            );
        }

        let Some(allocation_size_bytes) = allocation_size_bytes else {
            return script_command_invocation_memory_reservation_plan_with_status(
                FeralScriptCommandInvocationMemoryReservationStatus::MissingAllocationSize,
                object_abi,
                image_vmaddr_slide,
                None,
                None,
            );
        };
        if allocation_size_bytes == 0 {
            return script_command_invocation_memory_reservation_plan_with_status(
                FeralScriptCommandInvocationMemoryReservationStatus::MissingAllocationSize,
                object_abi,
                image_vmaddr_slide,
                None,
                Some(allocation_size_bytes),
            );
        }

        let Some(runtime_allocation_helper_vmaddr) =
            apply_vmaddr_slide(static_allocation_helper_vmaddr, image_vmaddr_slide)
        else {
            return script_command_invocation_memory_reservation_plan_with_status(
                FeralScriptCommandInvocationMemoryReservationStatus::InvalidImageSlide,
                object_abi,
                image_vmaddr_slide,
                None,
                Some(allocation_size_bytes),
            );
        };

        script_command_invocation_memory_reservation_plan_with_status(
            FeralScriptCommandInvocationMemoryReservationStatus::ReadyForGuardedAllocationHelperCall,
            object_abi,
            image_vmaddr_slide,
            Some(runtime_allocation_helper_vmaddr),
            Some(allocation_size_bytes),
        )
    }
}

impl FeralScriptCommandInvocationMemoryReservationReport {
    pub fn allocation_plan_from_components(
        &self,
        call_plan: &FeralScriptCommandCallPlan,
        parser_abi: &FeralScriptParserInputAbi,
        string_abi: &FeralScriptParserUnicodeStringAbi,
        registry_lookup: &FeralRuntimeScriptCommandRegistryLookupPlan,
    ) -> FeralScriptCommandInvocationAllocationPlan {
        FeralScriptCommandInvocationAllocationPlan::from_components(
            call_plan,
            parser_abi,
            string_abi,
            registry_lookup,
            Some(self.allocation_base_vmaddr),
        )
    }
}

impl FeralScriptCommandCurrentProcessReadinessPlan {
    pub fn from_components<F>(
        object_abi: &FeralScriptCommandObjectFactoryAbi,
        call_plan: &FeralScriptCommandCallPlan,
        parser_abi: &FeralScriptParserInputAbi,
        string_abi: &FeralScriptParserUnicodeStringAbi,
        registry_abi: &FeralScriptCommandRegistryAbiPlan,
        image_vmaddr_slide: i64,
        read_live_memory: F,
    ) -> Self
    where
        F: FnMut(u64, usize) -> Option<Vec<u8>>,
    {
        let mut readiness = Self {
            status: FeralScriptCommandCurrentProcessReadinessStatus::ReadyForCurrentProcessGuardedInvocation,
            command_name: call_plan.command_name.clone(),
            full_command: call_plan.full_command.clone(),
            image_vmaddr_slide,
            object_factory_abi_status: object_abi.status,
            call_plan_status: call_plan.status,
            parser_abi_status: parser_abi.status,
            string_abi_status: string_abi.status,
            runtime_registry_status: None,
            registry_lookup_status: None,
            reservation_status: None,
            sizing_allocation_status: None,
            live_registry_vmaddr: None,
            runtime_script_class_vmaddr: None,
            class_pointer_vmaddr: None,
            parser_class_pointer_offset: parser_abi.class_pointer_offset,
            handler_factory_vmaddr: None,
            runtime_allocation_helper_vmaddr: None,
            allocation_size_bytes: None,
            source_upstream:
                "M2TWEOP Code/M2TWEOP library/types/gameHelpers.cpp:488-529; types/gameHelpers.h:303-330; gameStringHelpers.cpp:77-101",
            unresolved_live_requirements: vec![
                "read live command registry state before handler execution",
                "reserve live Feral-owned memory through the guarded allocation helper",
                "copy and verify the aggregate invocation bytes before factory execution",
                "call factory and object method only after this readiness report is ready",
            ],
        };

        if object_abi.status
            != FeralScriptCommandObjectFactoryAbiStatus::ReadyForGuardedObjectFactoryDesign
        {
            readiness.status =
                FeralScriptCommandCurrentProcessReadinessStatus::ObjectFactoryAbiNotReady;
            return readiness;
        }
        if call_plan.status != FeralScriptCommandCallPlanStatus::ReadyForGuardedExecutor {
            readiness.status =
                FeralScriptCommandCurrentProcessReadinessStatus::ScriptCommandCallPlanNotReady;
            return readiness;
        }
        if parser_abi.status
            != FeralScriptParserInputAbiStatus::ReadyForGuardedParserInputLayoutDesign
        {
            readiness.status =
                FeralScriptCommandCurrentProcessReadinessStatus::ParserInputAbiNotReady;
            return readiness;
        }
        if string_abi.status
            != FeralScriptParserUnicodeStringAbiStatus::ReadyForGuardedUnicodeStringReaderDesign
        {
            readiness.status =
                FeralScriptCommandCurrentProcessReadinessStatus::UnicodeStringAbiNotReady;
            return readiness;
        }

        let mut read_live_memory = read_live_memory;
        let runtime_registry =
            registry_abi.with_runtime_reader(image_vmaddr_slide, &mut read_live_memory);
        readiness.runtime_registry_status = Some(runtime_registry.status);
        readiness.live_registry_vmaddr = runtime_registry.observed_live_registry_vmaddr;
        if runtime_registry.status
            != FeralRuntimeScriptCommandRegistryStatus::ReadyForGuardedRegistryLookup
        {
            readiness.status =
                FeralScriptCommandCurrentProcessReadinessStatus::RuntimeRegistryPlanNotReady;
            return readiness;
        }

        let registry_lookup =
            runtime_registry.lookup_command_class_with_reader(&mut read_live_memory);
        readiness.registry_lookup_status = Some(registry_lookup.status);
        readiness.runtime_script_class_vmaddr = registry_lookup.runtime_script_class_vmaddr;
        readiness.class_pointer_vmaddr = registry_lookup.observed_class_pointer_vmaddr;
        readiness.handler_factory_vmaddr = registry_lookup.observed_handler_factory_vmaddr;
        if registry_lookup.status
            != FeralRuntimeScriptCommandRegistryLookupStatus::ReadyForParserClassPointer
        {
            readiness.status =
                FeralScriptCommandCurrentProcessReadinessStatus::RegistryLookupNotReady;
            return readiness;
        }

        let sizing_allocation = FeralScriptCommandInvocationAllocationPlan::from_components(
            call_plan,
            parser_abi,
            string_abi,
            &registry_lookup,
            Some(FERAL_SCRIPT_INVOCATION_READINESS_SIZING_BASE_VMADDR),
        );
        readiness.sizing_allocation_status = Some(sizing_allocation.status);
        readiness.allocation_size_bytes = sizing_allocation.total_allocation_bytes;
        if sizing_allocation.status
            != FeralScriptCommandInvocationAllocationStatus::ReadyForGuardedInvocationAllocation
        {
            readiness.status =
                FeralScriptCommandCurrentProcessReadinessStatus::InvocationSizingNotReady;
            return readiness;
        }

        let reservation =
            FeralScriptCommandInvocationMemoryReservationPlan::from_object_factory_abi(
                object_abi,
                image_vmaddr_slide,
                sizing_allocation.total_allocation_bytes,
            );
        readiness.reservation_status = Some(reservation.status);
        readiness.runtime_allocation_helper_vmaddr = reservation.runtime_allocation_helper_vmaddr;
        readiness.allocation_size_bytes = reservation.allocation_size_bytes;
        if reservation.status
            != FeralScriptCommandInvocationMemoryReservationStatus::ReadyForGuardedAllocationHelperCall
        {
            readiness.status =
                FeralScriptCommandCurrentProcessReadinessStatus::ReservationPlanNotReady;
            return readiness;
        }

        readiness
    }

    pub fn is_ready_for_current_process_executor(&self) -> bool {
        self.status
            == FeralScriptCommandCurrentProcessReadinessStatus::ReadyForCurrentProcessGuardedInvocation
    }

    pub fn matches_reserved_invocation_plan(
        &self,
        plan: &FeralScriptCommandReservedGuardedInvocationPlan<'_>,
    ) -> bool {
        self.command_name == plan.call_plan.command_name
            && self.command_name == plan.reservation_plan.command_name
            && self.command_name == plan.parser_abi.command_name
            && self.command_name == plan.string_abi.command_name
            && self.full_command == plan.call_plan.full_command
            && self.image_vmaddr_slide == plan.reservation_plan.image_vmaddr_slide
            && self.call_plan_status == plan.call_plan.status
            && self.parser_abi_status == plan.parser_abi.status
            && self.string_abi_status == plan.string_abi.status
            && self.registry_lookup_status == Some(plan.registry_lookup.status)
            && self.reservation_status == Some(plan.reservation_plan.status)
            && self.runtime_script_class_vmaddr == plan.registry_lookup.runtime_script_class_vmaddr
            && self.class_pointer_vmaddr == plan.registry_lookup.observed_class_pointer_vmaddr
            && self.handler_factory_vmaddr == plan.registry_lookup.observed_handler_factory_vmaddr
            && self.runtime_allocation_helper_vmaddr
                == plan.reservation_plan.runtime_allocation_helper_vmaddr
            && self.allocation_size_bytes == plan.reservation_plan.allocation_size_bytes
    }
}

impl FeralScriptCommandCurrentProcessInvocationPlan {
    pub fn reserved_guarded_invocation_plan(
        &self,
    ) -> Option<FeralScriptCommandReservedGuardedInvocationPlan<'_>> {
        if !self.readiness.is_ready_for_current_process_executor() {
            return None;
        }
        let reservation_plan = self.reservation.as_ref()?;
        let registry_lookup = self.registry_lookup.as_ref()?;
        let plan = FeralScriptCommandReservedGuardedInvocationPlan {
            reservation_plan,
            call_plan: &self.call_plan,
            parser_abi: &self.parser_abi,
            string_abi: &self.string_abi,
            registry_lookup,
        };
        if self.readiness.matches_reserved_invocation_plan(&plan) {
            Some(plan)
        } else {
            None
        }
    }
}

impl FeralScriptCommandReadinessPollReport {
    pub fn final_attempt(&self) -> Option<&FeralScriptCommandReadinessPollAttempt> {
        self.attempts.last()
    }

    pub fn final_readiness(&self) -> Option<&FeralScriptCommandCurrentProcessReadinessPlan> {
        self.final_attempt().map(|attempt| &attempt.readiness)
    }

    pub fn is_ready(&self) -> bool {
        self.status == FeralScriptCommandReadinessPollStatus::Ready
    }
}

pub fn poll_feral_script_command_current_process_readiness<P, W>(
    requested_attempts: usize,
    mut readiness_plan: P,
    mut wait_between_attempts: W,
) -> FeralScriptCommandReadinessPollReport
where
    P: FnMut(usize) -> FeralScriptCommandCurrentProcessReadinessPlan,
    W: FnMut(usize),
{
    let requested_attempts = requested_attempts.max(1);
    let mut attempts = Vec::new();
    let mut status = FeralScriptCommandReadinessPollStatus::TimedOut;

    for attempt in 1..=requested_attempts {
        let readiness = readiness_plan(attempt);
        let is_ready = readiness.is_ready_for_current_process_executor();
        attempts.push(FeralScriptCommandReadinessPollAttempt { attempt, readiness });
        if is_ready {
            status = FeralScriptCommandReadinessPollStatus::Ready;
            break;
        }
        if attempt < requested_attempts {
            wait_between_attempts(attempt);
        }
    }

    FeralScriptCommandReadinessPollReport {
        status,
        requested_attempts,
        attempts,
    }
}

impl FeralScriptCommandInvocationAllocationPlan {
    pub fn from_components(
        call_plan: &FeralScriptCommandCallPlan,
        parser_abi: &FeralScriptParserInputAbi,
        string_abi: &FeralScriptParserUnicodeStringAbi,
        registry_lookup: &FeralRuntimeScriptCommandRegistryLookupPlan,
        allocation_base_vmaddr: Option<u64>,
    ) -> Self {
        let mut evidence = ScriptCommandInvocationAllocationEvidence::default();

        if call_plan.status != FeralScriptCommandCallPlanStatus::ReadyForGuardedExecutor {
            return script_command_invocation_allocation_plan_with_status(
                FeralScriptCommandInvocationAllocationStatus::ScriptCommandCallPlanNotReady,
                call_plan,
                allocation_base_vmaddr,
                evidence,
            );
        }

        let Some(base_vmaddr) = allocation_base_vmaddr else {
            return script_command_invocation_allocation_plan_with_status(
                FeralScriptCommandInvocationAllocationStatus::MissingAllocationBaseAddress,
                call_plan,
                allocation_base_vmaddr,
                evidence,
            );
        };
        if base_vmaddr == 0 {
            return script_command_invocation_allocation_plan_with_status(
                FeralScriptCommandInvocationAllocationStatus::MissingAllocationBaseAddress,
                call_plan,
                allocation_base_vmaddr,
                evidence,
            );
        }

        let mut full_command_nul_bytes = call_plan.full_command.as_bytes().to_vec();
        full_command_nul_bytes.push(0);

        let text_buffer_vmaddr = base_vmaddr;
        evidence.text_buffer_vmaddr = Some(text_buffer_vmaddr);
        let Some(unicode_pointer_pointer_vmaddr) =
            advance_aligned_vmaddr(text_buffer_vmaddr, full_command_nul_bytes.len())
        else {
            return script_command_invocation_allocation_plan_with_status(
                FeralScriptCommandInvocationAllocationStatus::InvalidAllocationRange,
                call_plan,
                allocation_base_vmaddr,
                evidence,
            );
        };
        evidence.unicode_pointer_pointer_vmaddr = Some(unicode_pointer_pointer_vmaddr);

        let Some(unicode_string_object_vmaddr) =
            advance_aligned_vmaddr(unicode_pointer_pointer_vmaddr, 8)
        else {
            return script_command_invocation_allocation_plan_with_status(
                FeralScriptCommandInvocationAllocationStatus::InvalidAllocationRange,
                call_plan,
                allocation_base_vmaddr,
                evidence,
            );
        };
        evidence.unicode_string_object_vmaddr = Some(unicode_string_object_vmaddr);

        let unicode_construction = string_abi.lua_command_construction_plan(
            Some(unicode_pointer_pointer_vmaddr),
            Some(unicode_string_object_vmaddr),
        );
        evidence.unicode_string_status = Some(unicode_construction.status);
        if unicode_construction.status
            != FeralScriptParserUnicodeStringConstructionStatus::ReadyForGuardedUnicodeStringAllocation
        {
            return script_command_invocation_allocation_plan_with_status(
                FeralScriptCommandInvocationAllocationStatus::UnicodeStringConstructionNotReady,
                call_plan,
                allocation_base_vmaddr,
                evidence,
            );
        }

        let Some(parser_input_vmaddr) = advance_aligned_vmaddr(
            unicode_string_object_vmaddr,
            unicode_construction.unicode_string_object_bytes.len(),
        ) else {
            return script_command_invocation_allocation_plan_with_status(
                FeralScriptCommandInvocationAllocationStatus::InvalidAllocationRange,
                call_plan,
                allocation_base_vmaddr,
                evidence,
            );
        };
        evidence.parser_input_vmaddr = Some(parser_input_vmaddr);

        let parser_construction = parser_abi.construction_plan_with_unicode_string(
            call_plan,
            registry_lookup,
            Some(text_buffer_vmaddr),
            &unicode_construction,
        );
        evidence.parser_input_status = Some(parser_construction.status);
        evidence.end_string_vmaddr = parser_construction.end_string_vmaddr;
        evidence.class_pointer_vmaddr = parser_construction.class_pointer_vmaddr;
        evidence.script_class_vmaddr = parser_construction.script_class_vmaddr;
        evidence.handler_factory_vmaddr = parser_construction.handler_factory_vmaddr;
        if parser_construction.status
            != FeralScriptParserInputConstructionStatus::ReadyForGuardedParserAllocation
        {
            return script_command_invocation_allocation_plan_with_status(
                FeralScriptCommandInvocationAllocationStatus::ParserInputConstructionNotReady,
                call_plan,
                allocation_base_vmaddr,
                evidence,
            );
        }

        let Some(end_vmaddr) = advance_aligned_vmaddr(
            parser_input_vmaddr,
            parser_construction.parser_input_bytes.len(),
        ) else {
            return script_command_invocation_allocation_plan_with_status(
                FeralScriptCommandInvocationAllocationStatus::InvalidAllocationRange,
                call_plan,
                allocation_base_vmaddr,
                evidence,
            );
        };
        let Some(total_allocation_bytes) = end_vmaddr
            .checked_sub(base_vmaddr)
            .and_then(|value| usize::try_from(value).ok())
        else {
            return script_command_invocation_allocation_plan_with_status(
                FeralScriptCommandInvocationAllocationStatus::InvalidAllocationRange,
                call_plan,
                allocation_base_vmaddr,
                evidence,
            );
        };
        evidence.total_allocation_bytes = Some(total_allocation_bytes);
        evidence.allocations = vec![
            FeralScriptCommandInvocationAllocation {
                kind: FeralScriptCommandInvocationAllocationKind::TextBuffer,
                runtime_vmaddr: text_buffer_vmaddr,
                bytes: full_command_nul_bytes,
                source_upstream: "M2TWEOP Code/M2TWEOP library/types/gameHelpers.cpp:488-529",
            },
            FeralScriptCommandInvocationAllocation {
                kind: FeralScriptCommandInvocationAllocationKind::UnicodePointerPointer,
                runtime_vmaddr: unicode_pointer_pointer_vmaddr,
                bytes: unicode_construction.pointer_pointer_bytes,
                source_upstream:
                    "M2TWEOP Code/M2TWEOP library/gameStringHelpers.cpp:77-101",
            },
            FeralScriptCommandInvocationAllocation {
                kind: FeralScriptCommandInvocationAllocationKind::UnicodeStringObject,
                runtime_vmaddr: unicode_string_object_vmaddr,
                bytes: unicode_construction.unicode_string_object_bytes,
                source_upstream:
                    "M2TWEOP Code/M2TWEOP library/gameStringHelpers.cpp:77-101; realGameTypes.h:271-276",
            },
            FeralScriptCommandInvocationAllocation {
                kind: FeralScriptCommandInvocationAllocationKind::ParserInput,
                runtime_vmaddr: parser_input_vmaddr,
                bytes: parser_construction.parser_input_bytes,
                source_upstream:
                    "M2TWEOP Code/M2TWEOP library/types/gameHelpers.h:303-330; types/gameHelpers.cpp:488-529",
            },
        ];

        script_command_invocation_allocation_plan_with_status(
            FeralScriptCommandInvocationAllocationStatus::ReadyForGuardedInvocationAllocation,
            call_plan,
            allocation_base_vmaddr,
            evidence,
        )
    }
}

impl FeralScriptCommandObjectFactoryInvocationPlan {
    pub fn from_verified_allocation(
        allocation_plan: &FeralScriptCommandInvocationAllocationPlan,
        allocation_report: &FeralScriptCommandInvocationAllocationReport,
    ) -> Self {
        if allocation_plan.status
            != FeralScriptCommandInvocationAllocationStatus::ReadyForGuardedInvocationAllocation
        {
            return script_command_object_factory_invocation_plan_with_status(
                FeralScriptCommandObjectFactoryInvocationStatus::AllocationPlanNotReady,
                allocation_plan,
                allocation_report.parser_input_vmaddr,
                allocation_report.handler_factory_vmaddr,
            );
        }

        if allocation_report.parser_input_vmaddr != allocation_plan.parser_input_vmaddr
            || allocation_report.handler_factory_vmaddr != allocation_plan.handler_factory_vmaddr
        {
            return script_command_object_factory_invocation_plan_with_status(
                FeralScriptCommandObjectFactoryInvocationStatus::AllocationReportMismatch,
                allocation_plan,
                allocation_report.parser_input_vmaddr,
                allocation_report.handler_factory_vmaddr,
            );
        }

        let Some(parser_input_vmaddr) = allocation_report.parser_input_vmaddr else {
            return script_command_object_factory_invocation_plan_with_status(
                FeralScriptCommandObjectFactoryInvocationStatus::MissingParserInputAddress,
                allocation_plan,
                allocation_report.parser_input_vmaddr,
                allocation_report.handler_factory_vmaddr,
            );
        };
        if parser_input_vmaddr == 0 {
            return script_command_object_factory_invocation_plan_with_status(
                FeralScriptCommandObjectFactoryInvocationStatus::MissingParserInputAddress,
                allocation_plan,
                allocation_report.parser_input_vmaddr,
                allocation_report.handler_factory_vmaddr,
            );
        }

        let Some(handler_factory_vmaddr) = allocation_report.handler_factory_vmaddr else {
            return script_command_object_factory_invocation_plan_with_status(
                FeralScriptCommandObjectFactoryInvocationStatus::MissingHandlerFactoryAddress,
                allocation_plan,
                allocation_report.parser_input_vmaddr,
                allocation_report.handler_factory_vmaddr,
            );
        };
        if handler_factory_vmaddr == 0 {
            return script_command_object_factory_invocation_plan_with_status(
                FeralScriptCommandObjectFactoryInvocationStatus::MissingHandlerFactoryAddress,
                allocation_plan,
                allocation_report.parser_input_vmaddr,
                allocation_report.handler_factory_vmaddr,
            );
        }

        script_command_object_factory_invocation_plan_with_status(
            FeralScriptCommandObjectFactoryInvocationStatus::ReadyForGuardedObjectFactoryCall,
            allocation_plan,
            Some(parser_input_vmaddr),
            Some(handler_factory_vmaddr),
        )
    }
}

impl FeralScriptCommandObjectMethodInvocationPlan {
    pub fn from_factory_report(
        factory_plan: &FeralScriptCommandObjectFactoryInvocationPlan,
        factory_report: &FeralScriptCommandObjectFactoryInvocationReport,
    ) -> Self {
        if factory_plan.status
            != FeralScriptCommandObjectFactoryInvocationStatus::ReadyForGuardedObjectFactoryCall
        {
            return script_command_object_method_invocation_plan_with_status(
                FeralScriptCommandObjectMethodInvocationStatus::FactoryPlanNotReady,
                factory_plan,
                factory_report.object_vmaddr,
            );
        }

        if factory_report.parser_input_vmaddr
            != factory_plan.parser_input_vmaddr.unwrap_or_default()
            || factory_report.handler_factory_vmaddr
                != factory_plan.handler_factory_vmaddr.unwrap_or_default()
        {
            return script_command_object_method_invocation_plan_with_status(
                FeralScriptCommandObjectMethodInvocationStatus::FactoryReportMismatch,
                factory_plan,
                factory_report.object_vmaddr,
            );
        }

        if factory_report.status
            != FeralScriptCommandObjectFactoryInvocationReportStatus::ObjectCreated
        {
            return script_command_object_method_invocation_plan_with_status(
                FeralScriptCommandObjectMethodInvocationStatus::FactoryReportNoObject,
                factory_plan,
                factory_report.object_vmaddr,
            );
        }

        let Some(object_vmaddr) = factory_report.object_vmaddr else {
            return script_command_object_method_invocation_plan_with_status(
                FeralScriptCommandObjectMethodInvocationStatus::MissingObjectAddress,
                factory_plan,
                factory_report.object_vmaddr,
            );
        };
        if object_vmaddr == 0 {
            return script_command_object_method_invocation_plan_with_status(
                FeralScriptCommandObjectMethodInvocationStatus::MissingObjectAddress,
                factory_plan,
                factory_report.object_vmaddr,
            );
        }

        script_command_object_method_invocation_plan_with_status(
            FeralScriptCommandObjectMethodInvocationStatus::ReadyForGuardedObjectMethodCall,
            factory_plan,
            Some(object_vmaddr),
        )
    }
}

impl FeralScriptParserInputAbi {
    pub fn construction_plan_with_unicode_string(
        &self,
        call_plan: &FeralScriptCommandCallPlan,
        registry_lookup: &FeralRuntimeScriptCommandRegistryLookupPlan,
        text_buffer_vmaddr: Option<u64>,
        unicode_construction: &FeralScriptParserUnicodeStringConstructionPlan,
    ) -> FeralScriptParserInputConstructionPlan {
        if unicode_construction.status
            != FeralScriptParserUnicodeStringConstructionStatus::ReadyForGuardedUnicodeStringAllocation
        {
            return script_parser_input_construction_plan_with_status(
                FeralScriptParserInputConstructionStatus::UnicodeStringConstructionNotReady,
                self,
                call_plan,
                registry_lookup,
                ScriptParserInputConstructionEvidence {
                    text_buffer_vmaddr,
                    unicode_pointer_pointer_vmaddr: unicode_construction
                        .unicode_pointer_pointer_vmaddr,
                    ..Default::default()
                },
            );
        }

        self.construction_plan(
            call_plan,
            registry_lookup,
            text_buffer_vmaddr,
            unicode_construction.unicode_pointer_pointer_vmaddr,
        )
    }

    pub fn construction_plan(
        &self,
        call_plan: &FeralScriptCommandCallPlan,
        registry_lookup: &FeralRuntimeScriptCommandRegistryLookupPlan,
        text_buffer_vmaddr: Option<u64>,
        unicode_pointer_pointer_vmaddr: Option<u64>,
    ) -> FeralScriptParserInputConstructionPlan {
        let mut evidence = ScriptParserInputConstructionEvidence {
            text_buffer_vmaddr,
            unicode_pointer_pointer_vmaddr,
            ..ScriptParserInputConstructionEvidence::default()
        };
        if self.status != FeralScriptParserInputAbiStatus::ReadyForGuardedParserInputLayoutDesign {
            return script_parser_input_construction_plan_with_status(
                FeralScriptParserInputConstructionStatus::ParserInputAbiNotReady,
                self,
                call_plan,
                registry_lookup,
                evidence,
            );
        }
        if call_plan.status != FeralScriptCommandCallPlanStatus::ReadyForGuardedExecutor {
            return script_parser_input_construction_plan_with_status(
                FeralScriptParserInputConstructionStatus::ScriptCommandCallPlanNotReady,
                self,
                call_plan,
                registry_lookup,
                evidence,
            );
        }
        if registry_lookup.status
            != FeralRuntimeScriptCommandRegistryLookupStatus::ReadyForParserClassPointer
        {
            return script_parser_input_construction_plan_with_status(
                FeralScriptParserInputConstructionStatus::RegistryLookupNotReady,
                self,
                call_plan,
                registry_lookup,
                evidence,
            );
        }
        let Some(text_buffer_vmaddr) = text_buffer_vmaddr else {
            return script_parser_input_construction_plan_with_status(
                FeralScriptParserInputConstructionStatus::MissingTextBufferAddress,
                self,
                call_plan,
                registry_lookup,
                evidence,
            );
        };
        if text_buffer_vmaddr == 0 {
            return script_parser_input_construction_plan_with_status(
                FeralScriptParserInputConstructionStatus::MissingTextBufferAddress,
                self,
                call_plan,
                registry_lookup,
                evidence,
            );
        }
        let Some(unicode_pointer_pointer_vmaddr) = unicode_pointer_pointer_vmaddr else {
            return script_parser_input_construction_plan_with_status(
                FeralScriptParserInputConstructionStatus::MissingUnicodePointerPointerAddress,
                self,
                call_plan,
                registry_lookup,
                evidence,
            );
        };
        if unicode_pointer_pointer_vmaddr == 0 {
            return script_parser_input_construction_plan_with_status(
                FeralScriptParserInputConstructionStatus::MissingUnicodePointerPointerAddress,
                self,
                call_plan,
                registry_lookup,
                evidence,
            );
        }

        let Some(end_string_vmaddr) =
            text_buffer_vmaddr.checked_add(call_plan.full_command.len() as u64)
        else {
            return script_parser_input_construction_plan_with_status(
                FeralScriptParserInputConstructionStatus::InvalidTextBufferRange,
                self,
                call_plan,
                registry_lookup,
                evidence,
            );
        };
        evidence.end_string_vmaddr = Some(end_string_vmaddr);
        let Some(fake_text_start_offset) = u32::try_from(call_plan.fake_text_start_offset).ok()
        else {
            return script_parser_input_construction_plan_with_status(
                FeralScriptParserInputConstructionStatus::InvalidTextBufferRange,
                self,
                call_plan,
                registry_lookup,
                evidence,
            );
        };

        let mut parser_input_bytes = vec![0; self.projected_size_bytes];
        let writes_succeeded = write_u64_le(
            &mut parser_input_bytes,
            self.text_buffer_offset,
            text_buffer_vmaddr,
        ) && write_u32_le(
            &mut parser_input_bytes,
            self.byte_size_offset,
            fake_text_start_offset,
        ) && write_u64_le(
            &mut parser_input_bytes,
            self.end_string_offset,
            end_string_vmaddr,
        ) && write_u64_le(
            &mut parser_input_bytes,
            self.unicode_pointer_pointer_offset,
            unicode_pointer_pointer_vmaddr,
        ) && write_u64_le(
            &mut parser_input_bytes,
            self.current_read_offset,
            text_buffer_vmaddr,
        ) && write_u64_le(
            &mut parser_input_bytes,
            self.current_line_offset,
            text_buffer_vmaddr,
        ) && write_u32_le(
            &mut parser_input_bytes,
            self.line_number_offset,
            1,
        ) && write_i32_le(
            &mut parser_input_bytes,
            FERAL_FAKE_TEXT_SENTINEL_OFFSET,
            FERAL_FAKE_TEXT_SENTINEL_VALUE,
        ) && write_u64_le(
            &mut parser_input_bytes,
            FERAL_FAKE_TEXT_ZERO_SENTINEL_OFFSET,
            0,
        ) && write_u64_le(
            &mut parser_input_bytes,
            self.class_pointer_offset,
            registry_lookup
                .observed_class_pointer_vmaddr
                .unwrap_or_default(),
        );
        evidence.parser_input_bytes = parser_input_bytes;
        let status = if writes_succeeded {
            FeralScriptParserInputConstructionStatus::ReadyForGuardedParserAllocation
        } else {
            FeralScriptParserInputConstructionStatus::InvalidTextBufferRange
        };

        script_parser_input_construction_plan_with_status(
            status,
            self,
            call_plan,
            registry_lookup,
            evidence,
        )
    }
}

fn runtime_script_command_registry_plan_from_static(
    status: FeralRuntimeScriptCommandRegistryStatus,
    static_plan: &FeralScriptCommandRegistryAbiPlan,
    image_vmaddr_slide: i64,
    runtime_global_registry_pointer_vmaddr: Option<u64>,
    runtime_registration_context_vmaddr: Option<u64>,
    runtime_handler_factory_vmaddr: Option<u64>,
    observed_live_registry_vmaddr: Option<u64>,
) -> FeralRuntimeScriptCommandRegistryPlan {
    FeralRuntimeScriptCommandRegistryPlan {
        status,
        command_name: static_plan.command_name.clone(),
        image_vmaddr_slide,
        static_global_registry_pointer_vmaddr: static_plan.global_registry_pointer_vmaddr,
        runtime_global_registry_pointer_vmaddr,
        observed_live_registry_vmaddr,
        runtime_registration_context_vmaddr,
        runtime_handler_factory_vmaddr,
        parser_class_pointer_offset: static_plan.parser_class_pointer_offset,
        unresolved_live_requirements: vec![
            "inspect live registry entry layout",
            "lookup command registry entry by command name",
            "copy classPointer into parser offset 0x40 before handler call",
        ],
    }
}

fn runtime_script_command_registry_lookup_plan(
    status: FeralRuntimeScriptCommandRegistryLookupStatus,
    registry_plan: &FeralRuntimeScriptCommandRegistryPlan,
    evidence: RuntimeScriptCommandRegistryLookupEvidence,
) -> FeralRuntimeScriptCommandRegistryLookupPlan {
    FeralRuntimeScriptCommandRegistryLookupPlan {
        status,
        command_name: registry_plan.command_name.clone(),
        live_registry_vmaddr: evidence.live_registry_vmaddr,
        runtime_entries_vmaddr: evidence.runtime_entries_vmaddr,
        registry_capacity: evidence.registry_capacity,
        entry_stride_bytes: SCRIPT_REGISTRY_ENTRY_STRIDE_BYTES,
        matched_entry_index: evidence.matched_entry_index,
        runtime_entry_vmaddr: evidence.runtime_entry_vmaddr,
        runtime_script_class_vmaddr: evidence.runtime_script_class_vmaddr,
        observed_class_pointer_vmaddr: evidence
            .observed_pair
            .map(|(class_pointer, _)| class_pointer),
        observed_handler_factory_vmaddr: evidence
            .observed_pair
            .map(|(_, handler_factory)| handler_factory),
        expected_class_pointer_vmaddr: evidence.expected_class_pointer_vmaddr,
        expected_handler_factory_vmaddr: registry_plan.runtime_handler_factory_vmaddr,
        parser_class_pointer_offset: registry_plan.parser_class_pointer_offset,
        unresolved_live_requirements: vec![
            "copy classPointer into parser offset 0x40",
            "construct unicodePointerPointer/createUniString for fakeTextInput",
            "invoke script object factory only behind a guarded native closure",
        ],
    }
}

fn script_parser_unicode_string_construction_plan_with_status(
    status: FeralScriptParserUnicodeStringConstructionStatus,
    string_abi: &FeralScriptParserUnicodeStringAbi,
    unicode_pointer_pointer_vmaddr: Option<u64>,
    unicode_string_object_vmaddr: Option<u64>,
    pointer_pointer_bytes: Vec<u8>,
    unicode_string_object_bytes: Vec<u8>,
) -> FeralScriptParserUnicodeStringConstructionPlan {
    FeralScriptParserUnicodeStringConstructionPlan {
        status,
        command_name: string_abi.command_name.clone(),
        path: FERAL_SCRIPT_LUA_COMMAND_PATH.to_owned(),
        unicode_pointer_pointer_vmaddr,
        unicode_string_object_vmaddr,
        allocation_size_bytes: source_projected_unicode_allocation_size_bytes(
            FERAL_SCRIPT_LUA_COMMAND_PATH,
            FERAL_SCRIPT_LUA_COMMAND_PATH.encode_utf16().count(),
        ),
        length_code_units: FERAL_SCRIPT_LUA_COMMAND_PATH.encode_utf16().count(),
        pointer_pointer_bytes,
        unicode_string_object_bytes,
        refcount_offset: FERAL_INLINE_UNICODE_REFCOUNT_OFFSET,
        length_offset: FERAL_INLINE_UNICODE_LENGTH_OFFSET,
        capacity_offset: FERAL_INLINE_UNICODE_CAPACITY_OFFSET,
        buffer_offset: FERAL_INLINE_UNICODE_BUFFER_OFFSET,
        source_upstream:
            "M2TWEOP Code/M2TWEOP library/gameStringHelpers.cpp:77-101; realGameTypes.h:271-276",
        unresolved_live_requirements: vec![
            "allocate/copy unicode pointer-pointer and object bytes in live process memory",
            "write parser offset 0x18 to unicodePointerPointer only after allocation succeeds",
            "prove live lifetime/cleanup before invoking script handlers repeatedly",
        ],
    }
}

fn source_projected_unicode_allocation_size_bytes(path: &str, code_unit_len: usize) -> usize {
    // Source projection from upstream `createUniString` allocation:
    // `(strlen(nonUniStr) + 6 + 4) * 2`. The Feral readers consume the same
    // inline header+buffer shape: refcount at 0x0, length at 0x2, capacity at
    // 0x4, UTF-16 data at 0x6.
    ((path.len() + 6 + 4) * 2).max(
        FERAL_INLINE_UNICODE_BUFFER_OFFSET
            .saturating_add(code_unit_len.saturating_add(1).saturating_mul(2)),
    )
}

fn read_live_c_string<F>(
    read_live_memory: &mut F,
    start_vmaddr: u64,
    max_len: usize,
) -> Option<String>
where
    F: FnMut(u64, usize) -> Option<Vec<u8>>,
{
    let mut bytes = Vec::new();
    for offset in 0..max_len {
        let vmaddr = start_vmaddr.checked_add(u64::try_from(offset).ok()?)?;
        let byte = read_live_memory(vmaddr, 1)?;
        let byte = *byte.first()?;
        if byte == 0 {
            return String::from_utf8(bytes).ok();
        }
        bytes.push(byte);
    }
    None
}

fn script_parser_input_construction_plan_with_status(
    status: FeralScriptParserInputConstructionStatus,
    parser_abi: &FeralScriptParserInputAbi,
    call_plan: &FeralScriptCommandCallPlan,
    registry_lookup: &FeralRuntimeScriptCommandRegistryLookupPlan,
    evidence: ScriptParserInputConstructionEvidence,
) -> FeralScriptParserInputConstructionPlan {
    let mut full_command_nul_bytes = call_plan.full_command.as_bytes().to_vec();
    full_command_nul_bytes.push(0);
    FeralScriptParserInputConstructionPlan {
        status,
        command_name: call_plan.command_name.clone(),
        args: call_plan.args.clone(),
        full_command: call_plan.full_command.clone(),
        full_command_nul_bytes,
        parser_input_bytes: evidence.parser_input_bytes,
        projected_size_bytes: parser_abi.projected_size_bytes,
        text_buffer_vmaddr: evidence.text_buffer_vmaddr,
        end_string_vmaddr: evidence.end_string_vmaddr,
        unicode_pointer_pointer_vmaddr: evidence.unicode_pointer_pointer_vmaddr,
        class_pointer_vmaddr: registry_lookup.observed_class_pointer_vmaddr,
        script_class_vmaddr: registry_lookup.runtime_script_class_vmaddr,
        handler_factory_vmaddr: registry_lookup.observed_handler_factory_vmaddr,
        fake_text_start_offset: call_plan.fake_text_start_offset,
        parser_class_pointer_offset: parser_abi.class_pointer_offset,
        source_upstream: parser_abi.source_upstream,
        unresolved_live_requirements: vec![
            "allocate/copy fullCommand text buffer in the Feral process",
            "obtain unicodePointerPointer via Feral createUniString(\"luaCommand\")",
            "call script object factory only behind a guarded native closure",
            "invoke created script object vtable only after factory success is proven",
        ],
    }
}

fn script_command_invocation_allocation_plan_with_status(
    status: FeralScriptCommandInvocationAllocationStatus,
    call_plan: &FeralScriptCommandCallPlan,
    allocation_base_vmaddr: Option<u64>,
    evidence: ScriptCommandInvocationAllocationEvidence,
) -> FeralScriptCommandInvocationAllocationPlan {
    FeralScriptCommandInvocationAllocationPlan {
        status,
        command_name: call_plan.command_name.clone(),
        args: call_plan.args.clone(),
        full_command: call_plan.full_command.clone(),
        allocation_base_vmaddr,
        total_allocation_bytes: evidence.total_allocation_bytes,
        text_buffer_vmaddr: evidence.text_buffer_vmaddr,
        unicode_pointer_pointer_vmaddr: evidence.unicode_pointer_pointer_vmaddr,
        unicode_string_object_vmaddr: evidence.unicode_string_object_vmaddr,
        parser_input_vmaddr: evidence.parser_input_vmaddr,
        end_string_vmaddr: evidence.end_string_vmaddr,
        class_pointer_vmaddr: evidence.class_pointer_vmaddr,
        script_class_vmaddr: evidence.script_class_vmaddr,
        handler_factory_vmaddr: evidence.handler_factory_vmaddr,
        unicode_string_status: evidence.unicode_string_status,
        parser_input_status: evidence.parser_input_status,
        allocations: evidence.allocations,
        source_upstream:
            "M2TWEOP Code/M2TWEOP library/types/gameHelpers.h:303-330; types/gameHelpers.cpp:488-529; gameStringHelpers.cpp:77-101",
        unresolved_live_requirements: vec![
            "reserve live Feral-owned memory for the full invocation allocation batch",
            "copy allocation bytes into live Feral-owned memory before invoking the handler",
            "call the script object factory only through a guarded native closure",
            "release or reuse allocations with proven lifetime semantics after invocation",
        ],
    }
}

fn script_command_invocation_memory_reservation_plan_with_status(
    status: FeralScriptCommandInvocationMemoryReservationStatus,
    object_abi: &FeralScriptCommandObjectFactoryAbi,
    image_vmaddr_slide: i64,
    runtime_allocation_helper_vmaddr: Option<u64>,
    allocation_size_bytes: Option<usize>,
) -> FeralScriptCommandInvocationMemoryReservationPlan {
    FeralScriptCommandInvocationMemoryReservationPlan {
        status,
        command_name: object_abi.command_name.clone(),
        image_vmaddr_slide,
        static_allocation_helper_vmaddr: object_abi.allocation_helper_vmaddr,
        runtime_allocation_helper_vmaddr,
        allocation_size_bytes,
        source_upstream:
            "M2TWEOP Code/M2TWEOP library/types/gameHelpers.cpp:488-529; gameStringHelpers.cpp:77-101",
        unresolved_live_requirements: vec![
            "call the Feral allocation helper only through a guarded native closure",
            "copy the planned invocation bytes into the returned live Feral-owned memory",
            "prove allocation lifetime/release semantics before wiring a live gameplay path",
        ],
    }
}

fn script_command_object_factory_invocation_plan_with_status(
    status: FeralScriptCommandObjectFactoryInvocationStatus,
    allocation_plan: &FeralScriptCommandInvocationAllocationPlan,
    parser_input_vmaddr: Option<u64>,
    handler_factory_vmaddr: Option<u64>,
) -> FeralScriptCommandObjectFactoryInvocationPlan {
    FeralScriptCommandObjectFactoryInvocationPlan {
        status,
        command_name: allocation_plan.command_name.clone(),
        parser_input_vmaddr,
        handler_factory_vmaddr,
        script_class_vmaddr: allocation_plan.script_class_vmaddr,
        object_vmaddr: None,
        source_upstream: "M2TWEOP Code/M2TWEOP library/types/gameHelpers.cpp:488-529",
        unresolved_live_requirements: vec![
            "call the Feral script object factory through a guarded native closure",
            "invoke the created object's vtable only after non-null factory success",
            "destroy or release the created object with source-faithful ownership semantics",
        ],
    }
}

fn script_command_object_method_invocation_plan_with_status(
    status: FeralScriptCommandObjectMethodInvocationStatus,
    factory_plan: &FeralScriptCommandObjectFactoryInvocationPlan,
    object_vmaddr: Option<u64>,
) -> FeralScriptCommandObjectMethodInvocationPlan {
    FeralScriptCommandObjectMethodInvocationPlan {
        status,
        command_name: factory_plan.command_name.clone(),
        object_vmaddr,
        source_upstream: "M2TWEOP Code/M2TWEOP library/types/gameHelpers.cpp:518-529",
        unresolved_live_requirements: vec![
            "read the created object's vtable in the live Feral process",
            "call the first vtable entry with source-faithful this-pointer semantics",
            "preserve upstream void-return Lua semantics",
            "release or reuse the created object with proven lifetime semantics",
        ],
    }
}

fn advance_aligned_vmaddr(base_vmaddr: u64, len: usize) -> Option<u64> {
    let len = u64::try_from(len).ok()?;
    let end = base_vmaddr.checked_add(len)?;
    align_up_vmaddr(end, FERAL_SCRIPT_INVOCATION_ALLOCATION_ALIGNMENT)
}

fn align_up_vmaddr(vmaddr: u64, alignment: u64) -> Option<u64> {
    if alignment == 0 || !alignment.is_power_of_two() {
        return None;
    }
    let mask = alignment - 1;
    vmaddr.checked_add(mask).map(|value| value & !mask)
}

fn write_u64_le(bytes: &mut [u8], offset: usize, value: u64) -> bool {
    let Some(slot) = bytes.get_mut(offset..offset + 8) else {
        return false;
    };
    slot.copy_from_slice(&value.to_le_bytes());
    true
}

fn write_u32_le(bytes: &mut [u8], offset: usize, value: u32) -> bool {
    let Some(slot) = bytes.get_mut(offset..offset + 4) else {
        return false;
    };
    slot.copy_from_slice(&value.to_le_bytes());
    true
}

fn write_u16_le(bytes: &mut [u8], offset: usize, value: u16) -> bool {
    let Some(slot) = bytes.get_mut(offset..offset + 2) else {
        return false;
    };
    slot.copy_from_slice(&value.to_le_bytes());
    true
}

fn write_i32_le(bytes: &mut [u8], offset: usize, value: i32) -> bool {
    let Some(slot) = bytes.get_mut(offset..offset + 4) else {
        return false;
    };
    slot.copy_from_slice(&value.to_le_bytes());
    true
}

fn first_mov_edi_immediate(
    bytes: &[u8],
    start_file_offset: usize,
    end_file_offset: usize,
) -> Option<(u32, usize)> {
    for instruction_file_offset in start_file_offset..end_file_offset.saturating_sub(4) {
        if bytes.get(instruction_file_offset) != Some(&0xbf) {
            continue;
        }
        let size = read_u32_le(bytes, instruction_file_offset + 1)?;
        return Some((size, instruction_file_offset));
    }
    None
}

fn first_relative_call_target_after_offset_within(
    bytes: &[u8],
    section: &MachOSection,
    file_offset: usize,
    max_distance: usize,
) -> Option<u64> {
    let section_size = usize::try_from(section.size).ok()?;
    let section_end = section.offset.checked_add(section_size)?;
    let scan_start = file_offset.checked_add(1)?;
    let scan_end = file_offset
        .checked_add(max_distance)?
        .min(section_end.saturating_sub(4));
    for call_file_offset in scan_start..=scan_end {
        if bytes.get(call_file_offset) != Some(&0xe8) {
            continue;
        }
        let displacement = read_i32_le(bytes, call_file_offset + 1)?;
        let call_vmaddr = file_offset_to_vmaddr_in_section(section, call_file_offset)?;
        let target = i128::from(call_vmaddr) + 5 + i128::from(displacement);
        if target < 0 || target > i128::from(u64::MAX) {
            return None;
        }
        return Some(target as u64);
    }
    None
}

fn first_object_register_after_allocation(
    register_moves: &[FunctionRegisterMove],
    allocation_file_offset: usize,
) -> Option<String> {
    register_moves.iter().find_map(|register_move| {
        if register_move.instruction_file_offset > allocation_file_offset
            && register_move.source_register == "rax"
            && register_move.destination_register != "rax"
        {
            Some(register_move.destination_register.clone())
        } else {
            None
        }
    })
}

fn constructor_call_for_object_and_parser(
    relative_calls: &[FunctionRelativeCall],
    register_moves: &[FunctionRegisterMove],
    object_register: &str,
    parser_saved_register: Option<&str>,
) -> Option<u64> {
    let parser_saved_register = parser_saved_register?;
    relative_calls.iter().find_map(|call| {
        let has_object_arg = register_moves.iter().any(|register_move| {
            register_move.instruction_vmaddr < call.call_vmaddr
                && call
                    .call_vmaddr
                    .saturating_sub(register_move.instruction_vmaddr)
                    <= 0x20
                && register_move.destination_register == "rdi"
                && register_move.source_register == object_register
        });
        let has_parser_arg = register_moves.iter().any(|register_move| {
            register_move.instruction_vmaddr < call.call_vmaddr
                && call
                    .call_vmaddr
                    .saturating_sub(register_move.instruction_vmaddr)
                    <= 0x20
                && register_move.destination_register == "rsi"
                && register_move.source_register == parser_saved_register
        });
        if has_object_arg && has_parser_arg {
            Some(call.target_vmaddr)
        } else {
            None
        }
    })
}

fn script_parser_input_abi_with_status(
    status: FeralScriptParserInputAbiStatus,
    command_name: &str,
    observed_access_offsets: Vec<i32>,
) -> FeralScriptParserInputAbi {
    FeralScriptParserInputAbi {
        status,
        command_name: command_name.to_owned(),
        // Source-projected 64-bit form of upstream `fakeTextInput`: pointer
        // fields widen to 8 bytes and keep the source field order.
        projected_size_bytes: 0x48,
        text_buffer_offset: 0x00,
        byte_size_offset: 0x08,
        end_string_offset: 0x10,
        unicode_pointer_pointer_offset: 0x18,
        current_read_offset: 0x20,
        current_line_offset: 0x28,
        line_number_offset: 0x30,
        class_pointer_offset: 0x40,
        observed_access_offsets,
        unresolved_runtime_fields: vec![
            "unicodePointerPointer/createUniString",
            "classPointer source pointer",
            "field_0x38 observed by Feral base constructor",
        ],
        source_upstream:
            "M2TWEOP Code/M2TWEOP library/types/gameHelpers.h:303-330; types/gameHelpers.cpp:488-529",
    }
}

fn parser_input_access_offsets_from_handler_calls(
    bytes: &[u8],
    sections: &[MachOSection],
    function_starts: &[u64],
    handler_scan: &FunctionAbiScanWindow,
    constructor_helper_vmaddr: Option<u64>,
    parser_save: Option<&FunctionRegisterMove>,
) -> Vec<i32> {
    let Some(parser_save) = parser_save else {
        return Vec::new();
    };
    let mut offsets = BTreeSet::<i32>::new();
    for call in &handler_scan.relative_calls {
        let Some(parser_argument_index) = parser_argument_index_for_handler_call(
            handler_scan,
            call,
            constructor_helper_vmaddr,
            parser_save,
        ) else {
            continue;
        };
        let Some(callee_scan) = function_abi_scan_window_at_vmaddr(
            bytes,
            sections,
            function_starts,
            call.target_vmaddr,
            SCRIPT_OBJECT_FACTORY_ABI_SCAN_BYTES,
        ) else {
            continue;
        };
        for access in memory_accesses_in_function(
            bytes,
            &callee_scan.code_section,
            callee_scan.function_file_offset,
            callee_scan.function_scan_end(),
        ) {
            if access.argument_index == Some(parser_argument_index) {
                offsets.insert(access.displacement);
            }
        }
    }
    offsets.into_iter().collect()
}

fn script_parser_path_abi_with_status(
    status: FeralScriptParserPathAbiStatus,
    command_name: &str,
    constructor_helper_vmaddr: Option<u64>,
    script_path_helper_vmaddr: Option<u64>,
    object_path_assign_helper_vmaddr: Option<u64>,
    object_script_path_field_offset: Option<usize>,
) -> FeralScriptParserPathAbi {
    FeralScriptParserPathAbi {
        status,
        command_name: command_name.to_owned(),
        constructor_helper_vmaddr,
        script_path_helper_vmaddr,
        object_path_assign_helper_vmaddr,
        unicode_pointer_pointer_offset: 0x18,
        object_script_path_field_offset,
        source_upstream:
            "M2TWEOP Code/M2TWEOP library/types/gameHelpers.h:303-330; types/gameHelpers.cpp:488-529; gameStringHelpers.cpp:77-101",
        unresolved_live_requirements: vec![
            "obtain unicodePointerPointer via Feral createUniString(\"luaCommand\")",
            "allocate/copy parser text buffer and parser input bytes in live process memory",
            "call object factory only behind guarded native closure",
        ],
    }
}

fn helper_body_reads_parser_unicode_pointer_pointer(
    bytes: &[u8],
    sections: &[MachOSection],
    function_starts: &[u64],
    helper_vmaddr: u64,
    unicode_pointer_pointer_offset: usize,
) -> bool {
    let Some(helper_scan) = function_abi_scan_window_at_vmaddr(
        bytes,
        sections,
        function_starts,
        helper_vmaddr,
        SCRIPT_PARSER_PATH_HELPER_SCAN_BYTES,
    ) else {
        return false;
    };
    let Some(helper_bytes) =
        bytes.get(helper_scan.function_file_offset..helper_scan.function_scan_end())
    else {
        return false;
    };
    let Ok(offset) = u8::try_from(unicode_pointer_pointer_offset) else {
        return false;
    };

    // Installed Feral evidence for the helper reached from the base script
    // object constructor:
    //   movq %rdi, %rbx
    //   addq $0x18, %rbx
    // The 0x18 source field is upstream fakeTextInput::unicodePointerPointer
    // widened to the x86_64 parser layout.
    let mov_then_add = [0x48, 0x89, 0xfb, 0x48, 0x83, 0xc3, offset];
    // Keep a second compact form for compiler/codegen drift while still
    // requiring the same rdi-based parser path and explicit source offset.
    let lea_from_parser = [0x48, 0x8d, 0x5f, offset];
    find_bytes(helper_bytes, &mov_then_add).is_some()
        || find_bytes(helper_bytes, &lea_from_parser).is_some()
}

fn object_script_path_field_offset_before_call(
    bytes: &[u8],
    constructor_scan: &FunctionAbiScanWindow,
    script_path_call: &FunctionRelativeCall,
) -> Option<usize> {
    let scan_start = constructor_scan.function_file_offset;
    let scan_end = script_path_call
        .call_file_offset
        .min(constructor_scan.function_scan_end());
    let constructor_prefix = bytes.get(scan_start..scan_end)?;
    // Installed Feral constructor evidence immediately before the path helper:
    //   leaq 0x18(%rdi), %rbx
    // which prepares the destination field in the script object. Accept the
    // equivalent addq form if the object register was moved into rbx first.
    for window in constructor_prefix.windows(4) {
        if window[0..3] == [0x48, 0x8d, 0x5f] {
            return Some(window[3] as usize);
        }
        if window[0..3] == [0x48, 0x83, 0xc3] {
            return Some(window[3] as usize);
        }
    }
    None
}

fn first_constructor_call_after(
    constructor_scan: &FunctionAbiScanWindow,
    call_vmaddr: u64,
) -> Option<u64> {
    constructor_scan
        .relative_calls
        .iter()
        .find(|candidate| candidate.call_vmaddr > call_vmaddr)
        .map(|candidate| candidate.target_vmaddr)
}

fn script_parser_unicode_string_abi_with_status(
    status: FeralScriptParserUnicodeStringAbiStatus,
    command_name: &str,
    script_path_helper_vmaddr: Option<u64>,
    unicode_pointer_pointer_offset: usize,
    length_helper_vmaddr: Option<u64>,
    buffer_helper_vmaddr: Option<u64>,
    path_helper_relative_call_count: usize,
) -> FeralScriptParserUnicodeStringAbi {
    FeralScriptParserUnicodeStringAbi {
        status,
        command_name: command_name.to_owned(),
        script_path_helper_vmaddr,
        unicode_pointer_pointer_offset,
        length_helper_vmaddr,
        buffer_helper_vmaddr,
        path_helper_relative_call_count,
        source_upstream:
            "M2TWEOP Code/M2TWEOP library/gameStringHelpers.cpp:77-101; types/gameHelpers.h:303-330",
        unresolved_live_requirements: vec![
            "construct a live Feral-compatible unicode string object",
            "prove allocator/createUniString equivalent before writing parser offset 0x18",
            "keep parser handler calls behind guarded native closures",
        ],
    }
}

fn parser_argument_index_for_handler_call(
    handler_scan: &FunctionAbiScanWindow,
    call: &FunctionRelativeCall,
    constructor_helper_vmaddr: Option<u64>,
    parser_save: &FunctionRegisterMove,
) -> Option<usize> {
    if Some(call.target_vmaddr) == constructor_helper_vmaddr {
        return Some(2);
    }
    if handler_scan.register_moves.iter().any(|register_move| {
        register_move.instruction_vmaddr < call.call_vmaddr
            && call
                .call_vmaddr
                .saturating_sub(register_move.instruction_vmaddr)
                <= 0x10
            && register_move.destination_register == "rdi"
            && register_move.source_register == parser_save.destination_register
    }) {
        return Some(1);
    }
    if call
        .call_vmaddr
        .saturating_sub(parser_save.instruction_vmaddr)
        <= 0x10
    {
        return Some(1);
    }
    None
}

fn script_command_registry_abi_not_ready(
    status: FeralScriptCommandRegistryAbiStatus,
    command_name: &str,
    helper_target_vmaddr: Option<u64>,
    registration_context_vmaddr: Option<u64>,
    handler_factory_vmaddr: Option<u64>,
) -> FeralScriptCommandRegistryAbiPlan {
    FeralScriptCommandRegistryAbiPlan {
        status,
        command_name: command_name.to_owned(),
        helper_target_vmaddr,
        global_registry_pointer_vmaddr: None,
        registry_header_allocation_size: None,
        registry_entries_allocation_size: None,
        initial_entry_capacity: None,
        entry_stride_bytes: None,
        registration_insert_helper_vmaddr: None,
        registration_context_vmaddr,
        handler_factory_vmaddr,
        parser_class_pointer_offset: 0x40,
        unresolved_live_requirements: vec![
            "live global registry pointer",
            "live command registry lookup result",
            "live classPointer value for parser offset 0x40",
        ],
        source_upstream: "M2TWEOP Code/M2TWEOP library/types/gameHelpers.cpp:456-529",
    }
}

fn script_command_registry_abi_from_scan(
    bytes: &[u8],
    segments: &[MachOSegment],
    layout: &FeralScriptCommandDispatchLayout,
    helper_scan: &FunctionAbiScanWindow,
    parser_class_pointer_offset: usize,
) -> FeralScriptCommandRegistryAbiPlan {
    let data_accesses = rip_relative_data_accesses_in_function(
        bytes,
        segments,
        &helper_scan.code_section,
        helper_scan.function_file_offset,
        helper_scan.function_scan_end(),
    );
    let global_registry_pointer_vmaddr = global_registry_pointer_from_accesses(&data_accesses);
    let allocation_sizes = mov_edi_immediates_in_range(
        bytes,
        helper_scan.function_file_offset,
        helper_scan.function_scan_end(),
    );
    let registry_header_allocation_size = allocation_sizes.first().copied();
    let registry_entries_allocation_size = allocation_sizes.get(1).copied();
    let entry_stride_bytes = Some(0x18);
    let initial_entry_capacity = registry_entries_allocation_size
        .and_then(|bytes| usize::try_from(bytes).ok())
        .zip(entry_stride_bytes)
        .map(|(bytes, stride)| bytes / stride);
    let registration_insert_helper_vmaddr = helper_scan
        .relative_calls
        .iter()
        .map(|call| call.target_vmaddr)
        .find(|target| *target < 0x1010_00000);

    let status = if global_registry_pointer_vmaddr.is_none() {
        FeralScriptCommandRegistryAbiStatus::MissingGlobalRegistryPointerEvidence
    } else if registry_header_allocation_size != Some(0x28)
        || registry_entries_allocation_size != Some(0xf0)
    {
        FeralScriptCommandRegistryAbiStatus::MissingRegistryAllocationEvidence
    } else if registration_insert_helper_vmaddr.is_none() {
        FeralScriptCommandRegistryAbiStatus::MissingRegistrationInsertHelperEvidence
    } else {
        FeralScriptCommandRegistryAbiStatus::ReadyForLiveRegistryLookupDesign
    };

    FeralScriptCommandRegistryAbiPlan {
        status,
        command_name: layout.command_name.clone(),
        helper_target_vmaddr: Some(layout.helper_target_vmaddr),
        global_registry_pointer_vmaddr,
        registry_header_allocation_size,
        registry_entries_allocation_size,
        initial_entry_capacity,
        entry_stride_bytes,
        registration_insert_helper_vmaddr,
        registration_context_vmaddr: layout.registration_context_vmaddr,
        handler_factory_vmaddr: Some(layout.handler_vmaddr),
        parser_class_pointer_offset,
        unresolved_live_requirements: vec![
            "read live global registry pointer",
            "lookup command registry entry by command name",
            "copy classPointer into parser offset 0x40 before handler call",
        ],
        source_upstream: "M2TWEOP Code/M2TWEOP library/types/gameHelpers.cpp:456-529",
    }
}

fn global_registry_pointer_from_accesses(accesses: &[RipRelativeDataAccess]) -> Option<u64> {
    accesses.iter().find_map(|read| {
        if read.access_kind != FunctionMemoryAccessKind::Read {
            return None;
        }
        accesses
            .iter()
            .any(|write| {
                write.access_kind == FunctionMemoryAccessKind::Write
                    && write.target_vmaddr == read.target_vmaddr
                    && write.target_segment_name.as_deref() == Some("__DATA")
            })
            .then_some(read.target_vmaddr)
    })
}

fn mov_edi_immediates_in_range(
    bytes: &[u8],
    start_file_offset: usize,
    end_file_offset: usize,
) -> Vec<u32> {
    let mut values = Vec::new();
    for instruction_file_offset in start_file_offset..end_file_offset.saturating_sub(4) {
        if bytes.get(instruction_file_offset) != Some(&0xbf) {
            continue;
        }
        if let Some(value) = read_u32_le(bytes, instruction_file_offset + 1) {
            values.push(value);
        }
    }
    values
}

fn catalog_data_seam_target(
    segments: &[MachOSegment],
    command_name: String,
    kind: FeralCatalogDataSeamTargetKind,
    static_vmaddr: u64,
) -> FeralCatalogDataSeamTarget {
    let segment = vmaddr_to_segment(segments, static_vmaddr);
    let status = match segment {
        Some(segment) if is_writable_data_segment(&segment.segname, segment.maxprot) => {
            FeralCatalogDataSeamTargetStatus::WritableDataSegment
        }
        Some(segment) if !is_data_segment_name(&segment.segname) => {
            FeralCatalogDataSeamTargetStatus::NotDataSegment
        }
        Some(_) => FeralCatalogDataSeamTargetStatus::WriteDeniedBySegmentMaxProtection,
        None => FeralCatalogDataSeamTargetStatus::MissingSegment,
    };

    FeralCatalogDataSeamTarget {
        command_name,
        kind,
        static_vmaddr,
        segment_name: segment.map(|segment| segment.segname.clone()),
        segment_max_protection: segment.map(|segment| segment.maxprot),
        segment_initial_protection: segment.map(|segment| segment.initprot),
        status,
    }
}

fn is_writable_data_segment(segname: &str, maxprot: i32) -> bool {
    is_data_segment_name(segname) && maxprot & MACH_VM_PROT_WRITE != 0
}

fn is_data_segment_name(segname: &str) -> bool {
    segname.starts_with("__DATA")
}

fn data_seam_runtime_read_len(kind: FeralCatalogDataSeamTargetKind) -> usize {
    match kind {
        FeralCatalogDataSeamTargetKind::ScriptRegistrationContext => 16,
        FeralCatalogDataSeamTargetKind::ConsoleTableBase => MAX_TABLE_ENTRY_BYTES as usize,
    }
}

pub fn feral_execute_guarded_data_seam_write_plan<FRead, FWrite>(
    plan: &FeralDataSeamGuardedWritePlan,
    mut read_live_memory: FRead,
    mut write_live_memory: FWrite,
) -> Result<FeralDataSeamGuardedWriteReport, FeralDataSeamGuardedWriteError>
where
    FRead: FnMut(u64, usize) -> Option<Vec<u8>>,
    FWrite: FnMut(u64, &[u8]) -> bool,
{
    if plan.status != FeralDataSeamGuardedWritePlanStatus::ReadyForGuardedNoopWrite {
        return Err(FeralDataSeamGuardedWriteError::PlanNotReady {
            status: plan.status,
        });
    }

    let mut targets_written = 0usize;
    let mut targets_restored = 0usize;
    let mut target_reports = Vec::new();
    for target in &plan.targets {
        let observed_before = read_live_memory(target.runtime_vmaddr, target.write_len)
            .ok_or_else(|| FeralDataSeamGuardedWriteError::MissingLiveBytes {
                command_name: target.command_name.clone(),
                kind: target.kind,
                runtime_vmaddr: target.runtime_vmaddr,
            })?;
        if observed_before != target.restore_bytes {
            return Err(FeralDataSeamGuardedWriteError::LiveBytesChanged {
                command_name: target.command_name.clone(),
                kind: target.kind,
                runtime_vmaddr: target.runtime_vmaddr,
                expected_bytes: target.restore_bytes.clone(),
                observed_bytes: observed_before,
            });
        }

        if !write_live_memory(target.runtime_vmaddr, &target.probe_bytes) {
            return Err(FeralDataSeamGuardedWriteError::ProbeWriteFailed {
                command_name: target.command_name.clone(),
                kind: target.kind,
                runtime_vmaddr: target.runtime_vmaddr,
            });
        }
        targets_written += 1;

        let observed_probe =
            read_live_memory(target.runtime_vmaddr, target.write_len).unwrap_or_default();
        if observed_probe != target.probe_bytes {
            let restored = write_live_memory(target.runtime_vmaddr, &target.restore_bytes);
            return Err(FeralDataSeamGuardedWriteError::ProbeVerifyFailed {
                command_name: target.command_name.clone(),
                kind: target.kind,
                runtime_vmaddr: target.runtime_vmaddr,
                expected_bytes: target.probe_bytes.clone(),
                observed_bytes: observed_probe,
                restored,
            });
        }

        if !write_live_memory(target.runtime_vmaddr, &target.restore_bytes) {
            return Err(FeralDataSeamGuardedWriteError::RestoreFailed {
                command_name: target.command_name.clone(),
                kind: target.kind,
                runtime_vmaddr: target.runtime_vmaddr,
            });
        }
        let observed_restored =
            read_live_memory(target.runtime_vmaddr, target.write_len).unwrap_or_default();
        if observed_restored != target.restore_bytes {
            return Err(FeralDataSeamGuardedWriteError::RestoreFailed {
                command_name: target.command_name.clone(),
                kind: target.kind,
                runtime_vmaddr: target.runtime_vmaddr,
            });
        }
        targets_restored += 1;
        target_reports.push(FeralDataSeamGuardedWriteTargetReport {
            command_name: target.command_name.clone(),
            kind: target.kind,
            static_vmaddr: target.static_vmaddr,
            runtime_vmaddr: target.runtime_vmaddr,
            write_len: target.write_len,
        });
    }

    Ok(FeralDataSeamGuardedWriteReport {
        status: FeralDataSeamGuardedWriteReportStatus::Restored,
        targets_written,
        targets_restored,
        target_reports,
    })
}

pub fn feral_execute_console_command_call_plan<F>(
    plan: &FeralConsoleCommandCallPlan,
    mut invoke_native_console_command: F,
) -> Result<FeralConsoleCommandCallReport, FeralConsoleCommandCallError>
where
    F: FnMut(&str, &str, &mut [u8]) -> bool,
{
    if plan.status != FeralConsoleCommandCallPlanStatus::ReadyForGuardedExecutor {
        return Err(FeralConsoleCommandCallError::PlanNotReady {
            status: plan.status,
        });
    }

    // Source basis: upstream `gameHelpers::callConsole` creates
    // `char buffer[100]{}`, delegates to `callGameConsoleCommand`, ignores the
    // returned bool for Lua-visible output, and returns "error" when
    // `buffer[0] == '\0'`.
    let mut error_buffer = vec![0u8; plan.error_buffer_len];
    let native_returned =
        invoke_native_console_command(&plan.command_name, &plan.args, &mut error_buffer);
    let (status, error_string) = if error_buffer.first().copied().unwrap_or_default() == 0 {
        (
            FeralConsoleCommandCallReportStatus::ReturnedFallbackError,
            plan.fallback_error.to_owned(),
        )
    } else {
        (
            FeralConsoleCommandCallReportStatus::ReturnedErrorBuffer,
            nul_terminated_lossy(&error_buffer),
        )
    };

    Ok(FeralConsoleCommandCallReport {
        status,
        command_name: plan.command_name.clone(),
        args: plan.args.clone(),
        native_returned,
        error_string,
    })
}

pub fn feral_execute_script_command_call_plan<F>(
    plan: &FeralScriptCommandCallPlan,
    mut invoke_native_script_command: F,
) -> Result<FeralScriptCommandCallReport, FeralScriptCommandCallError>
where
    F: FnMut(&FeralScriptCommandCallPlan) -> bool,
{
    if plan.status != FeralScriptCommandCallPlanStatus::ReadyForGuardedExecutor {
        return Err(FeralScriptCommandCallError::PlanNotReady {
            status: plan.status,
        });
    }

    // Source basis: upstream `gameHelpers::scriptCommand` is void-returning:
    // unknown classes or failed object creation log/return without a Lua value.
    // Keep the native result as report evidence for the future backend, but do
    // not invent a Lua-visible return.
    let native_returned = invoke_native_script_command(plan);
    Ok(FeralScriptCommandCallReport {
        status: if native_returned {
            FeralScriptCommandCallReportStatus::NativeExecuted
        } else {
            FeralScriptCommandCallReportStatus::NativeReturnedFalse
        },
        command_name: plan.command_name.clone(),
        args: plan.args.clone(),
        full_command: plan.full_command.clone(),
        fake_text_start_offset: plan.fake_text_start_offset,
    })
}

/// Call a Feral script-command allocation helper at a proven runtime address.
///
/// # Safety
///
/// `allocator_vmaddr` must point to a live function in the current process with
/// the C-compatible signature `unsafe extern "C" fn(usize) -> *mut c_void`.
/// The function must be valid to call on the current thread with
/// `allocation_size_bytes`.
pub unsafe fn feral_call_script_command_allocation_helper(
    allocator_vmaddr: u64,
    allocation_size_bytes: usize,
) -> Result<Option<u64>, FeralScriptCommandNativeCallError> {
    let function_pointer = native_function_pointer(
        FeralScriptCommandNativeCallKind::AllocationHelper,
        allocator_vmaddr,
    )?;
    // Source basis: Rust function-pointer types can be `unsafe extern "C"`;
    // the call remains guarded by this function's safety contract.
    let allocator = unsafe {
        std::mem::transmute::<*const (), FeralScriptCommandAllocationHelperCall>(function_pointer)
    };
    let allocation = unsafe { allocator(allocation_size_bytes) };
    Ok(non_null_vmaddr(allocation))
}

/// Call a Feral script-command object factory at a proven runtime address.
///
/// # Safety
///
/// `handler_factory_vmaddr` must point to a live function in the current
/// process with the C-compatible signature
/// `unsafe extern "C" fn(*mut c_void) -> *mut c_void`. `parser_input_vmaddr`
/// must point to a valid parser/fake-text object accepted by that factory.
pub unsafe fn feral_call_script_command_object_factory(
    handler_factory_vmaddr: u64,
    parser_input_vmaddr: u64,
) -> Result<Option<u64>, FeralScriptCommandNativeCallError> {
    let function_pointer = native_function_pointer(
        FeralScriptCommandNativeCallKind::ObjectFactory,
        handler_factory_vmaddr,
    )?;
    let factory = unsafe {
        std::mem::transmute::<*const (), FeralScriptCommandObjectFactoryCall>(function_pointer)
    };
    let object = unsafe { factory(parser_input_vmaddr as usize as *mut c_void) };
    Ok(non_null_vmaddr(object))
}

/// Call the first vtable entry on a Feral script-command object.
///
/// # Safety
///
/// `object_vmaddr` must identify a live script-command object in the current
/// process. `read_live_memory` must read bytes from the same process image and
/// must not fabricate the vtable or method pointer. The resolved vtable entry
/// must have a C-compatible this-call shape equivalent to
/// `unsafe extern "C" fn(*mut c_void)` for the current x86_64 macOS ABI.
pub unsafe fn feral_call_script_command_object_method_vtable_entry<R>(
    object_vmaddr: u64,
    mut read_live_memory: R,
) -> Result<(), FeralScriptCommandNativeCallError>
where
    R: FnMut(u64, usize) -> Option<Vec<u8>>,
{
    let object_bytes = read_live_memory(object_vmaddr, 8)
        .ok_or(FeralScriptCommandNativeCallError::MissingObjectVtableBytes { object_vmaddr })?;
    let vtable_vmaddr = read_u64_le(&object_bytes, 0)
        .ok_or(FeralScriptCommandNativeCallError::MissingObjectVtableBytes { object_vmaddr })?;
    if vtable_vmaddr == 0 {
        return Err(FeralScriptCommandNativeCallError::ObjectVtableNull { object_vmaddr });
    }

    let method_bytes = read_live_memory(vtable_vmaddr, 8).ok_or(
        FeralScriptCommandNativeCallError::MissingMethodPointerBytes {
            object_vmaddr,
            vtable_vmaddr,
        },
    )?;
    let method_vmaddr = read_u64_le(&method_bytes, 0).ok_or(
        FeralScriptCommandNativeCallError::MissingMethodPointerBytes {
            object_vmaddr,
            vtable_vmaddr,
        },
    )?;
    if method_vmaddr == 0 {
        return Err(FeralScriptCommandNativeCallError::MethodPointerNull {
            object_vmaddr,
            vtable_vmaddr,
        });
    }

    let function_pointer = native_function_pointer(
        FeralScriptCommandNativeCallKind::ObjectMethod,
        method_vmaddr,
    )?;
    let method = unsafe {
        std::mem::transmute::<*const (), FeralScriptCommandObjectMethodCall>(function_pointer)
    };
    unsafe { method(object_vmaddr as usize as *mut c_void) };
    Ok(())
}

pub fn feral_execute_script_command_invocation_memory_reservation_plan<F>(
    plan: &FeralScriptCommandInvocationMemoryReservationPlan,
    mut reserve_live_memory: F,
) -> Result<
    FeralScriptCommandInvocationMemoryReservationReport,
    FeralScriptCommandInvocationMemoryReservationError,
>
where
    F: FnMut(u64, usize) -> Option<u64>,
{
    if plan.status
        != FeralScriptCommandInvocationMemoryReservationStatus::ReadyForGuardedAllocationHelperCall
    {
        return Err(
            FeralScriptCommandInvocationMemoryReservationError::PlanNotReady {
                status: plan.status,
            },
        );
    }

    let allocator_vmaddr = plan.runtime_allocation_helper_vmaddr.ok_or(
        FeralScriptCommandInvocationMemoryReservationError::PlanNotReady {
            status: FeralScriptCommandInvocationMemoryReservationStatus::MissingAllocationHelper,
        },
    )?;
    let allocation_size_bytes = plan.allocation_size_bytes.ok_or(
        FeralScriptCommandInvocationMemoryReservationError::PlanNotReady {
            status: FeralScriptCommandInvocationMemoryReservationStatus::MissingAllocationSize,
        },
    )?;
    let allocation_base_vmaddr =
        reserve_live_memory(allocator_vmaddr, allocation_size_bytes).unwrap_or_default();
    if allocation_base_vmaddr == 0 {
        return Err(
            FeralScriptCommandInvocationMemoryReservationError::AllocatorReturnedNull {
                allocator_vmaddr,
                allocation_size_bytes,
            },
        );
    }

    Ok(FeralScriptCommandInvocationMemoryReservationReport {
        status: FeralScriptCommandInvocationMemoryReservationReportStatus::ReservedBaseAddress,
        command_name: plan.command_name.clone(),
        runtime_allocation_helper_vmaddr: allocator_vmaddr,
        allocation_size_bytes,
        allocation_base_vmaddr,
    })
}

pub fn feral_execute_script_command_invocation_allocation_plan<W, R>(
    plan: &FeralScriptCommandInvocationAllocationPlan,
    mut write_live_memory: W,
    mut read_live_memory: R,
) -> Result<FeralScriptCommandInvocationAllocationReport, FeralScriptCommandInvocationAllocationError>
where
    W: FnMut(u64, &[u8]) -> bool,
    R: FnMut(u64, usize) -> Option<Vec<u8>>,
{
    if plan.status
        != FeralScriptCommandInvocationAllocationStatus::ReadyForGuardedInvocationAllocation
    {
        return Err(FeralScriptCommandInvocationAllocationError::PlanNotReady {
            status: plan.status,
        });
    }

    let mut allocations_written = 0usize;
    let mut total_written_bytes = 0usize;
    for allocation in &plan.allocations {
        if !write_live_memory(allocation.runtime_vmaddr, &allocation.bytes) {
            return Err(FeralScriptCommandInvocationAllocationError::WriteFailed {
                kind: allocation.kind,
                runtime_vmaddr: allocation.runtime_vmaddr,
                len: allocation.bytes.len(),
            });
        }
        allocations_written += 1;
        total_written_bytes = total_written_bytes.saturating_add(allocation.bytes.len());

        let Some(observed_bytes) =
            read_live_memory(allocation.runtime_vmaddr, allocation.bytes.len())
        else {
            return Err(
                FeralScriptCommandInvocationAllocationError::VerifyMissingBytes {
                    kind: allocation.kind,
                    runtime_vmaddr: allocation.runtime_vmaddr,
                    len: allocation.bytes.len(),
                },
            );
        };
        if observed_bytes != allocation.bytes {
            return Err(FeralScriptCommandInvocationAllocationError::VerifyFailed {
                kind: allocation.kind,
                runtime_vmaddr: allocation.runtime_vmaddr,
                expected_bytes: allocation.bytes.clone(),
                observed_bytes,
            });
        }
    }

    Ok(FeralScriptCommandInvocationAllocationReport {
        status: FeralScriptCommandInvocationAllocationReportStatus::CopiedAndVerified,
        command_name: plan.command_name.clone(),
        allocations_written,
        total_written_bytes,
        parser_input_vmaddr: plan.parser_input_vmaddr,
        handler_factory_vmaddr: plan.handler_factory_vmaddr,
    })
}

pub fn feral_execute_script_command_object_factory_invocation_plan<F>(
    plan: &FeralScriptCommandObjectFactoryInvocationPlan,
    mut invoke_object_factory: F,
) -> Result<
    FeralScriptCommandObjectFactoryInvocationReport,
    FeralScriptCommandObjectFactoryInvocationError,
>
where
    F: FnMut(u64, u64) -> Option<u64>,
{
    if plan.status
        != FeralScriptCommandObjectFactoryInvocationStatus::ReadyForGuardedObjectFactoryCall
    {
        return Err(
            FeralScriptCommandObjectFactoryInvocationError::PlanNotReady {
                status: plan.status,
            },
        );
    }

    let parser_input_vmaddr = plan.parser_input_vmaddr.ok_or(
        FeralScriptCommandObjectFactoryInvocationError::PlanNotReady {
            status: FeralScriptCommandObjectFactoryInvocationStatus::MissingParserInputAddress,
        },
    )?;
    let handler_factory_vmaddr = plan.handler_factory_vmaddr.ok_or(
        FeralScriptCommandObjectFactoryInvocationError::PlanNotReady {
            status: FeralScriptCommandObjectFactoryInvocationStatus::MissingHandlerFactoryAddress,
        },
    )?;
    let object_vmaddr = invoke_object_factory(handler_factory_vmaddr, parser_input_vmaddr);

    Ok(FeralScriptCommandObjectFactoryInvocationReport {
        status: if object_vmaddr.is_some() {
            FeralScriptCommandObjectFactoryInvocationReportStatus::ObjectCreated
        } else {
            FeralScriptCommandObjectFactoryInvocationReportStatus::FactoryReturnedNull
        },
        command_name: plan.command_name.clone(),
        parser_input_vmaddr,
        handler_factory_vmaddr,
        object_vmaddr,
    })
}

pub fn feral_execute_script_command_object_method_invocation_plan<F>(
    plan: &FeralScriptCommandObjectMethodInvocationPlan,
    mut invoke_object_method: F,
) -> Result<
    FeralScriptCommandObjectMethodInvocationReport,
    FeralScriptCommandObjectMethodInvocationError,
>
where
    F: FnMut(u64) -> bool,
{
    if plan.status
        != FeralScriptCommandObjectMethodInvocationStatus::ReadyForGuardedObjectMethodCall
    {
        return Err(
            FeralScriptCommandObjectMethodInvocationError::PlanNotReady {
                status: plan.status,
            },
        );
    }

    let object_vmaddr = plan.object_vmaddr.ok_or(
        FeralScriptCommandObjectMethodInvocationError::PlanNotReady {
            status: FeralScriptCommandObjectMethodInvocationStatus::MissingObjectAddress,
        },
    )?;
    let native_returned = invoke_object_method(object_vmaddr);

    Ok(FeralScriptCommandObjectMethodInvocationReport {
        status: if native_returned {
            FeralScriptCommandObjectMethodInvocationReportStatus::NativeMethodInvoked
        } else {
            FeralScriptCommandObjectMethodInvocationReportStatus::NativeMethodReturnedFalse
        },
        command_name: plan.command_name.clone(),
        object_vmaddr,
    })
}

pub fn feral_execute_script_command_guarded_invocation<W, R, F, M>(
    allocation_plan: &FeralScriptCommandInvocationAllocationPlan,
    write_live_memory: W,
    read_live_memory: R,
    invoke_object_factory: F,
    invoke_object_method: M,
) -> Result<FeralScriptCommandGuardedInvocationReport, FeralScriptCommandGuardedInvocationError>
where
    W: FnMut(u64, &[u8]) -> bool,
    R: FnMut(u64, usize) -> Option<Vec<u8>>,
    F: FnMut(u64, u64) -> Option<u64>,
    M: FnMut(u64) -> bool,
{
    let allocation_report = feral_execute_script_command_invocation_allocation_plan(
        allocation_plan,
        write_live_memory,
        read_live_memory,
    )
    .map_err(FeralScriptCommandGuardedInvocationError::Allocation)?;

    let factory_plan = FeralScriptCommandObjectFactoryInvocationPlan::from_verified_allocation(
        allocation_plan,
        &allocation_report,
    );
    let factory_report = feral_execute_script_command_object_factory_invocation_plan(
        &factory_plan,
        invoke_object_factory,
    )
    .map_err(FeralScriptCommandGuardedInvocationError::Factory)?;

    if factory_report.status
        == FeralScriptCommandObjectFactoryInvocationReportStatus::FactoryReturnedNull
    {
        return Ok(FeralScriptCommandGuardedInvocationReport {
            status: FeralScriptCommandGuardedInvocationReportStatus::FactoryReturnedNull,
            command_name: allocation_plan.command_name.clone(),
            allocations_written: allocation_report.allocations_written,
            total_written_bytes: allocation_report.total_written_bytes,
            object_vmaddr: None,
        });
    }

    let method_plan = FeralScriptCommandObjectMethodInvocationPlan::from_factory_report(
        &factory_plan,
        &factory_report,
    );
    let method_report = feral_execute_script_command_object_method_invocation_plan(
        &method_plan,
        invoke_object_method,
    )
    .map_err(FeralScriptCommandGuardedInvocationError::Method)?;

    Ok(FeralScriptCommandGuardedInvocationReport {
        status: match method_report.status {
            FeralScriptCommandObjectMethodInvocationReportStatus::NativeMethodInvoked => {
                FeralScriptCommandGuardedInvocationReportStatus::ObjectMethodInvoked
            }
            FeralScriptCommandObjectMethodInvocationReportStatus::NativeMethodReturnedFalse => {
                FeralScriptCommandGuardedInvocationReportStatus::ObjectMethodReturnedFalse
            }
        },
        command_name: allocation_plan.command_name.clone(),
        allocations_written: allocation_report.allocations_written,
        total_written_bytes: allocation_report.total_written_bytes,
        object_vmaddr: Some(method_report.object_vmaddr),
    })
}

pub fn feral_execute_script_command_reserved_guarded_invocation<A, W, R, F, M>(
    plan: FeralScriptCommandReservedGuardedInvocationPlan<'_>,
    reserve_live_memory: A,
    write_live_memory: W,
    read_live_memory: R,
    invoke_object_factory: F,
    invoke_object_method: M,
) -> Result<FeralScriptCommandGuardedInvocationReport, FeralScriptCommandGuardedInvocationError>
where
    A: FnMut(u64, usize) -> Option<u64>,
    W: FnMut(u64, &[u8]) -> bool,
    R: FnMut(u64, usize) -> Option<Vec<u8>>,
    F: FnMut(u64, u64) -> Option<u64>,
    M: FnMut(u64) -> bool,
{
    let reservation_report = feral_execute_script_command_invocation_memory_reservation_plan(
        plan.reservation_plan,
        reserve_live_memory,
    )
    .map_err(FeralScriptCommandGuardedInvocationError::Reservation)?;
    let allocation_plan = reservation_report.allocation_plan_from_components(
        plan.call_plan,
        plan.parser_abi,
        plan.string_abi,
        plan.registry_lookup,
    );

    feral_execute_script_command_guarded_invocation(
        &allocation_plan,
        write_live_memory,
        read_live_memory,
        invoke_object_factory,
        invoke_object_method,
    )
}

/// Read bytes from the current process at a proven runtime address.
///
/// # Safety
///
/// `vmaddr..vmaddr + len` must be readable in the current process for `len`
/// bytes. Passing an unmapped or non-readable address is undefined behavior.
pub unsafe fn read_current_process_memory_bytes(vmaddr: u64, len: usize) -> Option<Vec<u8>> {
    if len == 0 {
        return Some(Vec::new());
    }
    if vmaddr == 0 {
        return None;
    }
    let address = usize::try_from(vmaddr).ok()?;
    // Source basis: `std::slice::from_raw_parts` forms a slice from a raw
    // pointer and length; the caller's safety contract proves the range.
    Some(unsafe { std::slice::from_raw_parts(address as *const u8, len) }.to_vec())
}

/// Write bytes into the current process at a proven runtime address.
///
/// # Safety
///
/// `vmaddr..vmaddr + bytes.len()` must be writable in the current process.
/// Passing an unmapped or non-writable address is undefined behavior.
pub unsafe fn write_current_process_memory_bytes(vmaddr: u64, bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return true;
    }
    if vmaddr == 0 {
        return false;
    }
    let Ok(address) = usize::try_from(vmaddr) else {
        return false;
    };
    // Source basis: `std::ptr::copy_nonoverlapping` copies `bytes.len()`
    // elements between non-overlapping valid memory regions; the caller's
    // safety contract proves the destination range.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), address as *mut u8, bytes.len()) };
    true
}

/// Execute the current-process script-command path only after a no-execute
/// readiness report has proven the live registry, allocation sizing, and
/// reservation prerequisites.
///
/// # Safety
///
/// In addition to the safety contract of
/// [`feral_execute_current_process_script_command_reserved_guarded_invocation`],
/// `readiness` and `plan` must describe the same command, dyld slide, registry
/// lookup, and reservation sizing. This wrapper enforces the readiness status
/// before any native function adapter can be reached.
pub unsafe fn feral_execute_current_process_script_command_if_ready(
    readiness: &FeralScriptCommandCurrentProcessReadinessPlan,
    plan: FeralScriptCommandReservedGuardedInvocationPlan<'_>,
) -> Result<
    FeralScriptCommandGuardedInvocationReport,
    FeralScriptCommandCurrentProcessInvocationError,
> {
    if !readiness.is_ready_for_current_process_executor() {
        return Err(FeralScriptCommandCurrentProcessInvocationError::Readiness(
            readiness.status,
        ));
    }
    if !readiness.matches_reserved_invocation_plan(&plan) {
        return Err(FeralScriptCommandCurrentProcessInvocationError::Readiness(
            FeralScriptCommandCurrentProcessReadinessStatus::InvocationPlanMismatch,
        ));
    }
    unsafe { feral_execute_current_process_script_command_reserved_guarded_invocation(plan) }
}

/// Execute the reserved script-command path against current-process memory and
/// native call adapters.
///
/// # Safety
///
/// Every runtime address embedded in `plan` must belong to the current process
/// and must satisfy the safety contracts of the allocation-helper,
/// object-factory, object-method, read, and write helpers used here. This is not
/// a launcher/playable entrypoint; callers must gate it behind live validation.
pub unsafe fn feral_execute_current_process_script_command_reserved_guarded_invocation(
    plan: FeralScriptCommandReservedGuardedInvocationPlan<'_>,
) -> Result<
    FeralScriptCommandGuardedInvocationReport,
    FeralScriptCommandCurrentProcessInvocationError,
> {
    let native_call_error = std::cell::RefCell::new(None::<FeralScriptCommandNativeCallError>);
    let report = feral_execute_script_command_reserved_guarded_invocation(
        plan,
        |allocator_vmaddr, allocation_size| match unsafe {
            feral_call_script_command_allocation_helper(allocator_vmaddr, allocation_size)
        } {
            Ok(allocation_vmaddr) => allocation_vmaddr,
            Err(error) => {
                native_call_error.replace(Some(error));
                None
            }
        },
        |runtime_vmaddr, bytes| unsafe {
            write_current_process_memory_bytes(runtime_vmaddr, bytes)
        },
        |runtime_vmaddr, len| unsafe { read_current_process_memory_bytes(runtime_vmaddr, len) },
        |handler_factory_vmaddr, parser_input_vmaddr| match unsafe {
            feral_call_script_command_object_factory(handler_factory_vmaddr, parser_input_vmaddr)
        } {
            Ok(object_vmaddr) => object_vmaddr,
            Err(error) => {
                native_call_error.replace(Some(error));
                None
            }
        },
        |object_vmaddr| match unsafe {
            feral_call_script_command_object_method_vtable_entry(object_vmaddr, |vmaddr, len| {
                read_current_process_memory_bytes(vmaddr, len)
            })
        } {
            Ok(()) => true,
            Err(error) => {
                native_call_error.replace(Some(error));
                false
            }
        },
    );

    if let Some(error) = native_call_error.into_inner() {
        return Err(FeralScriptCommandCurrentProcessInvocationError::NativeCall(
            error,
        ));
    }
    report.map_err(FeralScriptCommandCurrentProcessInvocationError::Guarded)
}

/// Build the source-faithful `gameHelpers::scriptCommand` component graph for
/// the current Feral process and execute it exactly once after a readiness
/// report has proven the same live registry/allocator/factory addresses.
///
/// # Safety
///
/// `readiness` must have been produced from the same `probe`, `bytes`, and
/// `runtime_data_seams` in the current process. The referenced Feral image must
/// still be loaded, and every runtime address reached through the registry,
/// allocator, factory, object, and vtable must remain valid for the current
/// thread. This is intentionally kept behind the live script-command smoke gate;
/// it is not a playable AGO launcher backend.
unsafe fn execute_current_process_live_script_command(
    probe: &MacOsHookProbe,
    bytes: &[u8],
    runtime_data_seams: &FeralRuntimeCatalogDataSeamPlan,
    lua_path: &str,
    command_name: &str,
    args: &str,
    readiness: &FeralScriptCommandCurrentProcessReadinessPlan,
) -> Result<
    FeralScriptCommandGuardedInvocationReport,
    FeralScriptCommandCurrentProcessInvocationError,
> {
    let invocation_plan = probe.feral_script_command_current_process_invocation_plan_with_reader(
        bytes,
        runtime_data_seams,
        lua_path,
        command_name,
        args,
        |vmaddr, len| unsafe { read_current_process_memory_bytes(vmaddr, len) },
    );
    let Some(reserved_plan) = invocation_plan.reserved_guarded_invocation_plan() else {
        let status = if invocation_plan
            .readiness
            .is_ready_for_current_process_executor()
        {
            FeralScriptCommandCurrentProcessReadinessStatus::InvocationPlanMismatch
        } else {
            invocation_plan.readiness.status
        };
        return Err(FeralScriptCommandCurrentProcessInvocationError::Readiness(
            status,
        ));
    };

    unsafe { feral_execute_current_process_script_command_if_ready(readiness, reserved_plan) }
}

unsafe fn execute_current_process_live_script_command_smoke(
    probe: &MacOsHookProbe,
    bytes: &[u8],
    runtime_data_seams: &FeralRuntimeCatalogDataSeamPlan,
    request: &MacOsScriptCommandDiagnosticRequest,
    readiness: &FeralScriptCommandCurrentProcessReadinessPlan,
) -> Result<
    FeralScriptCommandGuardedInvocationReport,
    FeralScriptCommandCurrentProcessInvocationError,
> {
    unsafe {
        execute_current_process_live_script_command(
            probe,
            bytes,
            runtime_data_seams,
            request.lua_path(),
            request.command_name(),
            request.args(),
            readiness,
        )
    }
}

#[cfg(target_os = "macos")]
/// Execute a guarded data-seam no-op write/restore plan against the current
/// process.
///
/// # Safety
///
/// Every target runtime address in `plan` must be a valid writable mapping in
/// the current process, and each target's byte range must be safe to read and
/// write for the requested length. The caller must only pass a plan derived
/// from the same live image and immediately preflighted with live reads.
pub unsafe fn execute_current_process_data_seam_noop_write_plan(
    plan: &FeralDataSeamGuardedWritePlan,
) -> Result<FeralDataSeamGuardedWriteReport, FeralDataSeamGuardedWriteError> {
    feral_execute_guarded_data_seam_write_plan(
        plan,
        |vmaddr, len| {
            if vmaddr == 0 || len == 0 {
                return None;
            }
            Some(unsafe { std::slice::from_raw_parts(vmaddr as usize as *const u8, len).to_vec() })
        },
        |vmaddr, bytes| {
            if vmaddr == 0 || bytes.is_empty() {
                return false;
            }
            unsafe {
                std::ptr::copy_nonoverlapping(
                    bytes.as_ptr(),
                    vmaddr as usize as *mut u8,
                    bytes.len(),
                );
            }
            true
        },
    )
}

fn incomplete_dry_run_patch_plan() -> FeralDryRunPatchPlan {
    FeralDryRunPatchPlan {
        status: FeralDryRunPatchPlanStatus::IncompleteHookPlan,
        function_patches: Vec::new(),
    }
}

/// Configure the exported no-op shims to call through to executable trampoline
/// entrypoints for both currently identified Feral helper families.
///
/// # Safety
///
/// Each `trampoline_vmaddr` must be a valid executable function entrypoint in
/// the current process with the matching helper-family C ABI. Supplying an
/// invalid address, an address from another process, or a function with the
/// wrong ABI is undefined behavior when the exported shim is invoked.
pub unsafe fn feral_configure_noop_call_throughs(
    targets: &[FeralCallThroughTarget],
) -> FeralCallThroughConfigurationStatus {
    let command = targets
        .iter()
        .find(|target| target.helper_kind == FeralHelperSignatureKind::CommandRegistration)
        .map(|target| target.trampoline_vmaddr)
        .filter(|vmaddr| *vmaddr != 0);
    let console = targets
        .iter()
        .find(|target| target.helper_kind == FeralHelperSignatureKind::ConsoleTableRegistration)
        .map(|target| target.trampoline_vmaddr)
        .filter(|vmaddr| *vmaddr != 0);

    let Some(command) = command else {
        feral_clear_noop_call_throughs();
        return FeralCallThroughConfigurationStatus::MissingCommandRegistration;
    };
    let Some(console) = console else {
        feral_clear_noop_call_throughs();
        return FeralCallThroughConfigurationStatus::MissingConsoleTableRegistration;
    };

    COMMAND_REGISTRATION_CALL_THROUGH.store(command as usize, Ordering::Release);
    CONSOLE_TABLE_REGISTRATION_CALL_THROUGH.store(console as usize, Ordering::Release);
    FeralCallThroughConfigurationStatus::Ready
}

pub fn feral_clear_noop_call_throughs() {
    COMMAND_REGISTRATION_CALL_THROUGH.store(0, Ordering::Release);
    CONSOLE_TABLE_REGISTRATION_CALL_THROUGH.store(0, Ordering::Release);
}

unsafe fn call_command_registration_original(
    target: usize,
    registration_context: *mut c_void,
    command_name: *const c_char,
    handler_function: *const c_void,
) {
    let original =
        unsafe { std::mem::transmute::<usize, FeralCommandRegistrationCallThrough>(target) };
    unsafe { original(registration_context, command_name, handler_function) };
}

unsafe fn call_console_table_original(
    target: usize,
    console_context: *mut c_void,
    table_base: *mut c_void,
    variant_payload: *mut c_void,
) {
    let original =
        unsafe { std::mem::transmute::<usize, FeralConsoleTableRegistrationCallThrough>(target) };
    unsafe { original(console_context, table_base, variant_payload) };
}

#[cfg(target_os = "macos")]
impl FeralExecutableTrampoline {
    pub fn allocate_writable(bytes: &[u8]) -> Result<Self, FeralExecutableTrampolineError> {
        if bytes.is_empty() {
            return Err(FeralExecutableTrampolineError::EmptyTrampoline);
        }

        // Source basis: macOS `sys/mman.h` exposes anonymous private mappings
        // with `PROT_READ | PROT_WRITE`, then permission changes with
        // `mprotect`. This disposable allocation is for trampoline bytes only;
        // it does not modify the game binary or any existing process code.
        let raw = unsafe {
            mmap(
                std::ptr::null_mut(),
                bytes.len(),
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANON,
                -1,
                0,
            )
        };
        if mmap_failed(raw) {
            return Err(FeralExecutableTrampolineError::AllocationFailed {
                errno: std::io::Error::last_os_error().raw_os_error(),
            });
        }
        let Some(ptr) = NonNull::new(raw.cast::<u8>()) else {
            return Err(FeralExecutableTrampolineError::AllocationFailed {
                errno: std::io::Error::last_os_error().raw_os_error(),
            });
        };
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.as_ptr(), bytes.len());
        }

        Ok(Self {
            ptr,
            len: bytes.len(),
            protection: FeralTrampolineMemoryProtection::ReadWrite,
        })
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn vmaddr(&self) -> u64 {
        self.ptr.as_ptr() as usize as u64
    }

    pub fn protection(&self) -> FeralTrampolineMemoryProtection {
        self.protection
    }

    pub fn protect_read_execute(&mut self) -> Result<(), FeralExecutableTrampolineError> {
        let result = unsafe {
            mprotect(
                self.ptr.as_ptr().cast::<c_void>(),
                self.len,
                PROT_READ | PROT_EXEC,
            )
        };
        if result != 0 {
            return Err(FeralExecutableTrampolineError::ProtectReadExecuteFailed {
                errno: std::io::Error::last_os_error().raw_os_error(),
            });
        }
        self.protection = FeralTrampolineMemoryProtection::ReadExecute;
        Ok(())
    }

    /// Snapshot bytes while the trampoline is still writable/readable.
    ///
    /// # Safety
    ///
    /// Callers must not use this after handing the mapping to foreign code or
    /// while another thread can mutate the mapping. Tests use it immediately
    /// after allocation to prove the relocation bytes were copied correctly.
    pub unsafe fn snapshot_bytes(&self) -> Vec<u8> {
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }.to_vec()
    }
}

#[cfg(target_os = "macos")]
impl Drop for FeralExecutableTrampoline {
    fn drop(&mut self) {
        let _ = unsafe { munmap(self.ptr.as_ptr().cast::<c_void>(), self.len) };
    }
}

#[cfg(target_os = "macos")]
impl FeralInlinePatch {
    /// Install a 12-byte x86_64 absolute jump into an already-mapped local
    /// process address and restore the original bytes when dropped.
    ///
    /// # Safety
    ///
    /// `target_vmaddr` must point to writable/protectable memory in the current
    /// process covering `overwrite_len` bytes. The caller must ensure no other
    /// thread executes or mutates the target range while this patch is installed.
    /// This helper is for disposable harnesses and future guarded Feral install
    /// code; it must not be used against the game binary without a batched live
    /// test gate.
    pub unsafe fn install_x86_64_absolute_jump(
        target_vmaddr: u64,
        overwrite_len: usize,
        replacement_vmaddr: u64,
    ) -> Result<Self, FeralInlinePatchError> {
        if overwrite_len < X86_64_ABSOLUTE_JUMP_BYTES {
            return Err(FeralInlinePatchError::InvalidOverwriteLength { overwrite_len });
        }
        let Some(target) = NonNull::new(target_vmaddr as usize as *mut u8) else {
            return Err(FeralInlinePatchError::InvalidTargetAddress);
        };
        let Some((page_start, page_len)) =
            page_protection_range(target.as_ptr() as usize, overwrite_len)
        else {
            return Err(FeralInlinePatchError::InvalidTargetAddress);
        };
        let original_bytes =
            unsafe { std::slice::from_raw_parts(target.as_ptr(), overwrite_len) }.to_vec();
        protect_range(page_start, page_len, PROT_READ | PROT_WRITE)
            .map_err(|failure| FeralInlinePatchError::ProtectReadWriteFailed { failure })?;
        let patch_bytes = nop_padded_absolute_jump(replacement_vmaddr, overwrite_len);
        unsafe {
            std::ptr::copy_nonoverlapping(patch_bytes.as_ptr(), target.as_ptr(), overwrite_len);
        }
        protect_range(page_start, page_len, PROT_READ | PROT_EXEC)
            .map_err(|failure| FeralInlinePatchError::ProtectReadExecuteFailed { failure })?;

        Ok(Self {
            target,
            overwrite_len,
            original_bytes,
            page_start,
            page_len,
        })
    }

    pub fn overwrite_len(&self) -> usize {
        self.overwrite_len
    }

    pub fn original_bytes(&self) -> &[u8] {
        &self.original_bytes
    }
}

#[cfg(target_os = "macos")]
impl Drop for FeralInlinePatch {
    fn drop(&mut self) {
        if protect_range(self.page_start, self.page_len, PROT_READ | PROT_WRITE).is_ok() {
            unsafe {
                std::ptr::copy_nonoverlapping(
                    self.original_bytes.as_ptr(),
                    self.target.as_ptr(),
                    self.overwrite_len,
                );
            }
            let _ = protect_range(self.page_start, self.page_len, PROT_READ | PROT_EXEC);
        }
    }
}

#[cfg(target_os = "macos")]
impl FeralLocalGuardedHookHarness {
    /// Build a complete guarded hook harness in caller-provided local mappings.
    ///
    /// This allocates executable trampoline mappings, configures the exported
    /// shim call-through targets to those trampoline addresses, and patches the
    /// supplied local patch targets to jump to the exported shims. It is a local
    /// harness primitive; passing game addresses is intentionally unsafe and
    /// must remain behind the separate batched live-launch gate.
    ///
    /// # Safety
    ///
    /// Every `local_target.target_vmaddr` must point to a protectable range in
    /// this process with at least `overwrite_len` bytes, and no other thread may
    /// execute or mutate those ranges while the harness is installed.
    pub unsafe fn install(
        probe: &MacOsHookProbe,
        bytes: &[u8],
        local_targets: &[FeralLocalPatchTarget],
    ) -> Result<Self, FeralLocalGuardedHookHarnessError> {
        let trampoline_plan = probe.feral_trampoline_plan(bytes);
        if trampoline_plan.status != FeralTrampolinePlanStatus::ReadyForRuntimeShimResolution {
            return Err(
                FeralLocalGuardedHookHarnessError::IncompleteTrampolinePlan {
                    status: trampoline_plan.status,
                },
            );
        }

        let mut trampolines = Vec::new();
        let mut call_through_targets = Vec::new();
        for trampoline in &trampoline_plan.function_trampolines {
            let mut allocation =
                FeralExecutableTrampoline::allocate_writable(&trampoline.trampoline_bytes)
                    .map_err(
                        |error| FeralLocalGuardedHookHarnessError::TrampolineAllocation {
                            helper_kind: trampoline.helper_kind,
                            error,
                        },
                    )?;
            allocation.protect_read_execute().map_err(|error| {
                FeralLocalGuardedHookHarnessError::TrampolineProtect {
                    helper_kind: trampoline.helper_kind,
                    error,
                }
            })?;
            call_through_targets.push(FeralCallThroughTarget {
                helper_kind: trampoline.helper_kind,
                trampoline_vmaddr: allocation.vmaddr(),
            });
            trampolines.push(allocation);
        }

        let shim_targets = feral_resolved_noop_shim_targets();
        let install_plan =
            probe.feral_guarded_noop_install_plan(bytes, &shim_targets, &call_through_targets);
        if install_plan.status != FeralGuardedNoopInstallStatus::ReadyForGuardedInstall {
            return Err(FeralLocalGuardedHookHarnessError::InvalidInstallPlan {
                status: install_plan.status,
            });
        }

        let configuration_status =
            unsafe { feral_configure_noop_call_throughs(&call_through_targets) };
        if configuration_status != FeralCallThroughConfigurationStatus::Ready {
            return Err(
                FeralLocalGuardedHookHarnessError::CallThroughConfiguration {
                    status: configuration_status,
                },
            );
        }

        let mut patches = Vec::new();
        for shim in &install_plan.function_shims {
            let Some(local_target) = local_targets
                .iter()
                .find(|target| target.helper_kind == shim.helper_kind)
            else {
                feral_clear_noop_call_throughs();
                return Err(FeralLocalGuardedHookHarnessError::MissingLocalPatchTarget {
                    helper_kind: shim.helper_kind,
                });
            };
            if local_target.overwrite_len < shim.overwrite_len {
                feral_clear_noop_call_throughs();
                return Err(
                    FeralLocalGuardedHookHarnessError::LocalPatchTargetTooShort {
                        helper_kind: shim.helper_kind,
                        overwrite_len: local_target.overwrite_len,
                        required_len: shim.overwrite_len,
                    },
                );
            }
            let patch = unsafe {
                FeralInlinePatch::install_x86_64_absolute_jump(
                    local_target.target_vmaddr,
                    shim.overwrite_len,
                    shim.shim_vmaddr,
                )
            }
            .map_err(|error| {
                feral_clear_noop_call_throughs();
                FeralLocalGuardedHookHarnessError::InlinePatch {
                    helper_kind: shim.helper_kind,
                    error,
                }
            })?;
            patches.push(patch);
        }

        Ok(Self {
            status: install_plan.status,
            call_through_targets,
            _trampolines: trampolines,
            patches,
        })
    }

    pub fn status(&self) -> FeralGuardedNoopInstallStatus {
        self.status
    }

    pub fn installed_patch_count(&self) -> usize {
        self.patches.len()
    }

    pub fn call_through_targets(&self) -> &[FeralCallThroughTarget] {
        &self.call_through_targets
    }
}

#[cfg(target_os = "macos")]
impl Drop for FeralLocalGuardedHookHarness {
    fn drop(&mut self) {
        feral_clear_noop_call_throughs();
    }
}

#[cfg(target_os = "macos")]
impl FeralRuntimeGuardedHookHarness {
    /// Install guarded no-op shims into already-validated runtime helper
    /// addresses.
    ///
    /// This is the primitive that can eventually sit behind the explicit live
    /// patch gate. It requires a `ReadyForGuardedRuntimeInstall` mapping plan,
    /// allocates per-helper call-through trampolines with slid return jumps,
    /// configures the exported Rust shims to call those trampolines, and patches
    /// each runtime helper entrypoint to the matching exported shim. Tests cover
    /// only disposable mappings; callers must not use this against the Feral
    /// process until the separate sparse live-patch gate is enabled.
    ///
    /// # Safety
    ///
    /// Every `runtime_target_vmaddr` in `mapping_plan` must point to a
    /// protectable executable range in the current process, no other thread may
    /// execute/mutate those ranges while installing, and the mapped helper ABIs
    /// must match the exported shim call-through signatures.
    pub unsafe fn install(
        mapping_plan: &FeralRuntimeAddressMappingPlan,
    ) -> Result<Self, FeralRuntimeGuardedHookHarnessError> {
        if mapping_plan.status != FeralRuntimeAddressMappingStatus::ReadyForGuardedRuntimeInstall {
            return Err(
                FeralRuntimeGuardedHookHarnessError::AddressMappingNotReady {
                    status: mapping_plan.status,
                },
            );
        }

        let mut trampolines = Vec::new();
        let mut call_through_targets = Vec::new();
        for mapping in &mapping_plan.function_mappings {
            if mapping.status != FeralRuntimeFunctionMappingStatus::Ready {
                return Err(
                    FeralRuntimeGuardedHookHarnessError::FunctionMappingNotReady {
                        helper_kind: mapping.helper_kind,
                        status: mapping.status,
                    },
                );
            }
            let mut allocation =
                FeralExecutableTrampoline::allocate_writable(&mapping.runtime_trampoline_bytes)
                    .map_err(
                        |error| FeralRuntimeGuardedHookHarnessError::TrampolineAllocation {
                            helper_kind: mapping.helper_kind,
                            error,
                        },
                    )?;
            allocation.protect_read_execute().map_err(|error| {
                FeralRuntimeGuardedHookHarnessError::TrampolineProtect {
                    helper_kind: mapping.helper_kind,
                    error,
                }
            })?;
            call_through_targets.push(FeralCallThroughTarget {
                helper_kind: mapping.helper_kind,
                trampoline_vmaddr: allocation.vmaddr(),
            });
            trampolines.push(allocation);
        }

        let configuration_status =
            unsafe { feral_configure_noop_call_throughs(&call_through_targets) };
        if configuration_status != FeralCallThroughConfigurationStatus::Ready {
            return Err(
                FeralRuntimeGuardedHookHarnessError::CallThroughConfiguration {
                    status: configuration_status,
                },
            );
        }

        let shim_targets = feral_resolved_noop_shim_targets();
        let mut patches = Vec::new();
        for mapping in &mapping_plan.function_mappings {
            let Some(shim_vmaddr) = shim_targets
                .iter()
                .find(|target| target.helper_kind == mapping.helper_kind)
                .map(|target| target.shim_vmaddr)
            else {
                feral_clear_noop_call_throughs();
                return Err(FeralRuntimeGuardedHookHarnessError::MissingShimTarget {
                    helper_kind: mapping.helper_kind,
                });
            };
            let patch = unsafe {
                FeralInlinePatch::install_x86_64_absolute_jump(
                    mapping.runtime_target_vmaddr,
                    mapping.overwrite_len,
                    shim_vmaddr,
                )
            }
            .map_err(|error| {
                feral_clear_noop_call_throughs();
                FeralRuntimeGuardedHookHarnessError::InlinePatch {
                    helper_kind: mapping.helper_kind,
                    error,
                }
            })?;
            patches.push(patch);
        }

        Ok(Self {
            status: mapping_plan.status,
            call_through_targets,
            _trampolines: trampolines,
            patches,
        })
    }

    pub fn status(&self) -> FeralRuntimeAddressMappingStatus {
        self.status
    }

    pub fn installed_patch_count(&self) -> usize {
        self.patches.len()
    }

    pub fn call_through_targets(&self) -> &[FeralCallThroughTarget] {
        &self.call_through_targets
    }
}

#[cfg(target_os = "macos")]
impl Drop for FeralRuntimeGuardedHookHarness {
    fn drop(&mut self) {
        feral_clear_noop_call_throughs();
    }
}

#[cfg(target_os = "macos")]
fn mmap_failed(ptr: *mut c_void) -> bool {
    ptr as isize == -1
}

#[cfg(target_os = "macos")]
fn protect_range(
    page_start: usize,
    page_len: usize,
    protection: c_int,
) -> Result<(), FeralMemoryProtectionFailure> {
    let result = unsafe { mprotect(page_start as *mut c_void, page_len, protection) };
    if result == 0 {
        Ok(())
    } else {
        let mprotect_errno = std::io::Error::last_os_error().raw_os_error();
        let mach_result = unsafe {
            mach_vm_protect(
                mach_task_self_,
                page_start as u64,
                page_len as u64,
                FALSE,
                protection,
            )
        };
        if mach_result == KERN_SUCCESS {
            Ok(())
        } else {
            Err(FeralMemoryProtectionFailure {
                mprotect_errno,
                mach_vm_protect_return: Some(mach_result),
            })
        }
    }
}

#[cfg(target_os = "macos")]
fn page_protection_range(address: usize, len: usize) -> Option<(usize, usize)> {
    if address == 0 || len == 0 {
        return None;
    }
    let page_size = host_page_size();
    let page_start = (address / page_size) * page_size;
    let end = address.checked_add(len)?;
    let page_end = end.checked_add(page_size.checked_sub(1)?)? / page_size * page_size;
    Some((page_start, page_end.checked_sub(page_start)?))
}

fn patchable_absolute_jump_window(
    bytes: &[u8],
    function_file_offset: usize,
) -> Option<(usize, usize)> {
    // Source basis: Intel SDM documents `MOV r64, imm64` (`REX.W + B8+rd`) and
    // near/absolute indirect `JMP r/m64` (`FF /4`). A portable in-process shim
    // cannot assume the Rust dylib lands within rel32 range, so the dry-run
    // plan reserves 12 bytes for `movabs rax, imm64; jmp rax`. We only accept
    // observed whole prologue instructions that are safe to relocate later; an
    // unknown byte before the 12-byte window rejects the dry run.
    let mut cursor = function_file_offset;
    let mut relocated_instruction_count = 0usize;
    while cursor.checked_sub(function_file_offset)? < X86_64_ABSOLUTE_JUMP_BYTES {
        let length = decode_patchable_prologue_instruction(bytes, cursor)?;
        cursor = cursor.checked_add(length)?;
        relocated_instruction_count += 1;
    }
    Some((cursor - function_file_offset, relocated_instruction_count))
}

fn x86_64_absolute_jump_bytes(target_vmaddr: u64) -> [u8; X86_64_ABSOLUTE_JUMP_BYTES] {
    // Source basis: Intel SDM encodes `MOV r64, imm64` as `REX.W + B8+rd`
    // and near absolute indirect jump as `FF /4`. This is a byte preview for
    // a future guarded hook path; this function does not write process memory.
    let mut bytes = [0u8; X86_64_ABSOLUTE_JUMP_BYTES];
    bytes[0] = 0x48;
    bytes[1] = 0xb8;
    bytes[2..10].copy_from_slice(&target_vmaddr.to_le_bytes());
    bytes[10] = 0xff;
    bytes[11] = 0xe0;
    bytes
}

fn nop_padded_absolute_jump(target_vmaddr: u64, overwrite_len: usize) -> Vec<u8> {
    let mut bytes = x86_64_absolute_jump_bytes(target_vmaddr).to_vec();
    if overwrite_len > bytes.len() {
        bytes.extend(std::iter::repeat_n(0x90, overwrite_len - bytes.len()));
    }
    bytes
}

fn nul_terminated_lossy(bytes: &[u8]) -> String {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn apply_vmaddr_slide(vmaddr: u64, slide: i64) -> Option<u64> {
    if slide >= 0 {
        vmaddr.checked_add(slide as u64)
    } else {
        vmaddr.checked_sub(slide.unsigned_abs())
    }
}

fn native_function_pointer(
    kind: FeralScriptCommandNativeCallKind,
    vmaddr: u64,
) -> Result<*const (), FeralScriptCommandNativeCallError> {
    if vmaddr == 0 {
        return Err(FeralScriptCommandNativeCallError::NullFunctionAddress { kind });
    }
    let address = usize::try_from(vmaddr).map_err(|_| {
        FeralScriptCommandNativeCallError::FunctionAddressOutOfRange { kind, vmaddr }
    })?;
    Ok(address as *const ())
}

fn non_null_vmaddr(pointer: *mut c_void) -> Option<u64> {
    let vmaddr = pointer as usize as u64;
    (vmaddr != 0).then_some(vmaddr)
}

fn host_page_aligned_len(len: usize) -> usize {
    let page_size = host_page_size();
    if len == 0 {
        return 0;
    }
    let Some(adjusted) = len.checked_add(page_size.saturating_sub(1)) else {
        return len;
    };
    (adjusted / page_size) * page_size
}

fn host_page_size() -> usize {
    // Source basis: Mach executable trampolines will eventually be allocated
    // and protected at page granularity (`vm_allocate`/`vm_protect`). The
    // current slice only records the host page-aligned reservation size.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let page_size = unsafe { getpagesize() };
        usize::try_from(page_size)
            .ok()
            .filter(|size| *size > 0)
            .unwrap_or(4096)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        4096
    }
}

fn decode_patchable_prologue_instruction(bytes: &[u8], offset: usize) -> Option<usize> {
    match bytes.get(offset).copied()? {
        0x50..=0x57 => return Some(1),
        0x41 if matches!(bytes.get(offset + 1), Some(0x50..=0x57)) => return Some(2),
        _ => {}
    }

    if let Some((_, _, _, _, length)) =
        parse_register_to_register_move_at(bytes, &synthetic_code_section_for_bytes(bytes), offset)
    {
        return Some(length);
    }

    match bytes.get(offset..offset + 4) {
        Some([0x48, 0x83, 0xec, _]) | Some([0x48, 0x83, 0xe4, _]) => return Some(4),
        _ => {}
    }
    if let Some([0x48, 0x81, 0xec, _, _, _, _]) = bytes.get(offset..offset + 7) {
        return Some(7);
    }

    None
}

fn synthetic_code_section_for_bytes(bytes: &[u8]) -> MachOSection {
    MachOSection {
        sectname: "__text".to_owned(),
        segname: "__TEXT".to_owned(),
        addr: 0,
        size: bytes.len() as u64,
        offset: 0,
        flags: S_ATTR_PURE_INSTRUCTIONS,
    }
}

pub fn dyld_insert_launch_argv(app_bundle: PathBuf, mod_path: &str) -> Vec<String> {
    FeralLaunchCommand::new(app_bundle, mod_path).argv()
}

pub fn dyld_insert_launch_argv_with_runtime(
    app_bundle: PathBuf,
    mod_path: &str,
    dylib_path: PathBuf,
    runtime_log_path: PathBuf,
) -> Vec<String> {
    FeralDyldInsertLaunchCommand::new(app_bundle, mod_path, dylib_path, runtime_log_path).argv()
}

pub fn feral_mod_arg_from_args(args: impl IntoIterator<Item = String>) -> Option<String> {
    args.into_iter()
        .find_map(|arg| arg.strip_prefix("--features.mod=").map(ToOwned::to_owned))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MacOsScriptCommandBackendMode {
    Disabled,
    CurrentProcessDiagnostic { game_binary_path: PathBuf },
}

#[derive(Debug, Clone)]
pub struct MacOsFeralBackend {
    log_path: PathBuf,
    script_command_backend_mode: MacOsScriptCommandBackendMode,
    script_command_execution_policy: FeralScriptCommandInvocationExecutionPolicy,
}

impl MacOsFeralBackend {
    pub fn new(log_path: PathBuf) -> Self {
        Self {
            log_path,
            script_command_backend_mode: MacOsScriptCommandBackendMode::Disabled,
            script_command_execution_policy:
                FeralScriptCommandInvocationExecutionPolicy::one_shot_diagnostic(),
        }
    }

    pub fn log_path(&self) -> &Path {
        &self.log_path
    }

    pub fn with_script_command_backend_mode(
        mut self,
        script_command_backend_mode: MacOsScriptCommandBackendMode,
    ) -> Self {
        self.script_command_backend_mode = script_command_backend_mode;
        self
    }

    pub fn with_script_command_execution_policy(
        mut self,
        script_command_execution_policy: FeralScriptCommandInvocationExecutionPolicy,
    ) -> Self {
        self.script_command_execution_policy = script_command_execution_policy;
        self
    }

    pub fn script_command_backend_mode(&self) -> &MacOsScriptCommandBackendMode {
        &self.script_command_backend_mode
    }

    pub fn script_command_execution_policy(&self) -> &FeralScriptCommandInvocationExecutionPolicy {
        &self.script_command_execution_policy
    }

    fn append_backend_log_line(&self, line: &str) -> Result<(), GameBackendError> {
        append_log_line(&self.log_path, line).map_err(|error| {
            GameBackendError::Message(format!("could not record macOS backend event: {error}"))
        })
    }

    fn run_current_process_script_command_diagnostic(
        &mut self,
        command: &str,
        args: &str,
        game_binary_path: &Path,
    ) -> Result<(), GameBackendError> {
        self.append_backend_log_line(&format!(
            "script_command_backend mode=current-process-diagnostic command={} args={}",
            command, args
        ))?;

        if !game_binary_path.exists() {
            self.append_backend_log_line(&format!(
                "script_command_backend status=skipped reason=missing_game_binary path={} no_memory_patched=true no_code_patched=true native_called=false",
                game_binary_path.display()
            ))?;
            return Err(GameBackendError::NativeHookRequired);
        }

        let bytes = match std::fs::read(game_binary_path) {
            Ok(bytes) => bytes,
            Err(error) => {
                self.append_backend_log_line(&format!(
                    "script_command_backend status=skipped reason=cannot_read_game_binary path={} error={} no_memory_patched=true no_code_patched=true native_called=false",
                    game_binary_path.display(),
                    error
                ))?;
                return Err(GameBackendError::NativeHookRequired);
            }
        };
        let Some(image) = find_current_process_dyld_image(game_binary_path) else {
            self.append_backend_log_line(&format!(
                "script_command_backend status=skipped reason=image_not_loaded path={} no_memory_patched=true no_code_patched=true native_called=false",
                game_binary_path.display()
            ))?;
            return Err(GameBackendError::NativeHookRequired);
        };

        let probe = MacOsHookProbe::from_bytes(&bytes);
        run_loaded_script_command_backend_diagnostic_with_probe(
            LoadedScriptCommandBackendDiagnostic {
                log_path: &self.log_path,
                command,
                args,
                image_path: &image.path,
                probe: &probe,
                bytes: &bytes,
                image_vmaddr_slide: image.vmaddr_slide,
            },
            &mut self.script_command_execution_policy,
            |vmaddr, len| unsafe { read_current_process_memory_bytes(vmaddr, len) },
            |readiness, reserved_plan| unsafe {
                feral_execute_current_process_script_command_if_ready(readiness, reserved_plan)
            },
        )
    }
}

fn append_script_command_backend_log_line(
    log_path: &Path,
    line: &str,
) -> Result<(), GameBackendError> {
    append_log_line(log_path, line).map_err(|error| {
        GameBackendError::Message(format!("could not record macOS backend event: {error}"))
    })
}

struct LoadedScriptCommandBackendDiagnostic<'a> {
    log_path: &'a Path,
    command: &'a str,
    args: &'a str,
    image_path: &'a Path,
    probe: &'a MacOsHookProbe,
    bytes: &'a [u8],
    image_vmaddr_slide: i64,
}

fn run_loaded_script_command_backend_diagnostic_with_probe<R, E>(
    diagnostic: LoadedScriptCommandBackendDiagnostic<'_>,
    execution_policy: &mut FeralScriptCommandInvocationExecutionPolicy,
    mut read_live_memory: R,
    execute_guarded_invocation: E,
) -> Result<(), GameBackendError>
where
    R: FnMut(u64, usize) -> Option<Vec<u8>>,
    E: for<'a> FnOnce(
        &FeralScriptCommandCurrentProcessReadinessPlan,
        FeralScriptCommandReservedGuardedInvocationPlan<'a>,
    ) -> Result<
        FeralScriptCommandGuardedInvocationReport,
        FeralScriptCommandCurrentProcessInvocationError,
    >,
{
    let policy_decision = execution_policy.evaluate();
    append_script_command_backend_log_line(
        diagnostic.log_path,
        &format!(
            "script_command_backend execution_policy mode={:?} status={:?} dispatch={:?} cleanup={:?} successful_invocations={} native_call_allowed={} unresolved={}",
            execution_policy.mode,
            policy_decision.status,
            execution_policy.dispatch_contract,
            execution_policy.cleanup_contract,
            execution_policy.successful_invocations,
            policy_decision.native_call_allowed,
            policy_decision.unresolved_live_requirements.join("|")
        ),
    )?;
    if !policy_decision.native_call_allowed {
        append_script_command_backend_log_line(
            diagnostic.log_path,
            &format!(
                "script_command_backend status=skipped reason=execution_policy_refused policy_status={:?} command={} image={} no_memory_patched=true no_code_patched=true native_called=false",
                policy_decision.status,
                diagnostic.command,
                diagnostic.image_path.display()
            ),
        )?;
        return Err(GameBackendError::NativeHookRequired);
    }

    if diagnostic.probe.verdict() != MacOsHookProbeVerdict::ReadyForAddressMapping {
        append_script_command_backend_log_line(
            diagnostic.log_path,
            &format!(
                "script_command_backend status=skipped reason=static_probe_not_ready verdict={:?} path={} no_memory_patched=true no_code_patched=true native_called=false",
                diagnostic.probe.verdict(),
                diagnostic.image_path.display()
            ),
        )?;
        return Err(GameBackendError::NativeHookRequired);
    }

    let catalog_data_mapping_plan = diagnostic
        .probe
        .feral_runtime_catalog_data_seam_plan_with_reader(
            diagnostic.bytes,
            diagnostic.image_vmaddr_slide,
            &mut read_live_memory,
        );
    if catalog_data_mapping_plan.status
        != FeralRuntimeCatalogDataSeamStatus::ReadyForGuardedDataSeamValidation
    {
        append_script_command_backend_log_line(
            diagnostic.log_path,
            &format!(
                "script_command_backend status=skipped reason=data_mapping_not_ready mapping_status={:?} image={} no_memory_patched=true no_code_patched=true native_called=false",
                catalog_data_mapping_plan.status,
                diagnostic.image_path.display()
            ),
        )?;
        return Err(GameBackendError::NativeHookRequired);
    }

    let invocation_plan = diagnostic
        .probe
        .feral_script_command_current_process_invocation_plan_with_reader(
            diagnostic.bytes,
            &catalog_data_mapping_plan,
            "M2TWEOP.scriptCommand",
            diagnostic.command,
            diagnostic.args,
            read_live_memory,
        );
    let readiness = invocation_plan.readiness.clone();
    let Some(reserved_plan) = invocation_plan.reserved_guarded_invocation_plan() else {
        append_script_command_backend_log_line(
            diagnostic.log_path,
            &format!(
                "script_command_backend status=skipped reason=readiness_not_ready readiness_status={:?} command={} live_registry={} script_class_slot={} class_pointer={} handler_factory={} allocator={} allocation_size={} no_memory_patched=true no_code_patched=true native_called=false",
                readiness.status,
                readiness.command_name,
                hex_option(readiness.live_registry_vmaddr),
                hex_option(readiness.runtime_script_class_vmaddr),
                hex_option(readiness.class_pointer_vmaddr),
                hex_option(readiness.handler_factory_vmaddr),
                hex_option(readiness.runtime_allocation_helper_vmaddr),
                readiness
                    .allocation_size_bytes
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "<missing>".to_owned())
            ),
        )?;
        return Err(GameBackendError::NativeHookRequired);
    };

    match execute_guarded_invocation(&readiness, reserved_plan) {
        Ok(report) => {
            execution_policy.record_successful_invocation();
            append_script_command_backend_log_line(
                diagnostic.log_path,
                &format!(
                    "script_command_backend status=executed report_status={:?} command={} allocations_written={} total_written_bytes={} object={} policy_status={:?} successful_invocations={} memory_written=true native_called=true no_memory_patched=false no_code_patched=true",
                    report.status,
                    report.command_name,
                    report.allocations_written,
                    report.total_written_bytes,
                    hex_option(report.object_vmaddr),
                    policy_decision.status,
                    execution_policy.successful_invocations
                ),
            )?;
            Ok(())
        }
        Err(error) => {
            append_script_command_backend_log_line(
                diagnostic.log_path,
                &format!(
                    "script_command_backend status=failed error={:?} memory_written=unknown native_called=unknown no_memory_patched=false no_code_patched=true",
                    error
                ),
            )?;
            Err(GameBackendError::Message(format!(
                "macOS scriptCommand backend diagnostic failed: {error:?}"
            )))
        }
    }
}

impl GameBackend for MacOsFeralBackend {
    fn script_command(&mut self, command: &str, args: &str) -> Result<(), GameBackendError> {
        match self.script_command_backend_mode.clone() {
            MacOsScriptCommandBackendMode::Disabled => {
                append_log_line(
                    &self.log_path,
                    &format!(
                        "native_hook_required backend=macos-feral hook=scriptCommand command={} args={}",
                        command, args
                    ),
                )
                .map_err(|error| {
                    GameBackendError::Message(format!(
                        "could not record macOS scriptCommand hook attempt: {error}"
                    ))
                })?;
                Err(GameBackendError::NativeHookRequired)
            }
            MacOsScriptCommandBackendMode::CurrentProcessDiagnostic { game_binary_path } => {
                self.run_current_process_script_command_diagnostic(command, args, &game_binary_path)
            }
        }
    }

    fn call_console(&mut self, command: &str, args: &str) -> Result<String, GameBackendError> {
        append_log_line(
            &self.log_path,
            &format!(
                "native_hook_required backend=macos-feral hook=callConsole command={} args={}",
                command, args
            ),
        )
        .map_err(|error| {
            GameBackendError::Message(format!(
                "could not record macOS callConsole hook attempt: {error}"
            ))
        })?;
        Err(GameBackendError::NativeHookRequired)
    }
}

fn script_command_readiness_marker_line(
    readiness: &FeralScriptCommandCurrentProcessReadinessPlan,
    image_path: &Path,
) -> String {
    format!(
        "hook_script_command_readiness command={} status={:?} full_command={} slide={} image={} object_abi={:?} call_plan={:?} parser_abi={:?} string_abi={:?} runtime_registry={} registry_lookup={} reservation={} sizing_allocation={} live_registry={} script_class_slot={} class_pointer={} handler_factory={} allocator={} allocation_size={} no_memory_patched=true",
        readiness.command_name,
        readiness.status,
        readiness.full_command,
        readiness.image_vmaddr_slide,
        image_path.display(),
        readiness.object_factory_abi_status,
        readiness.call_plan_status,
        readiness.parser_abi_status,
        readiness.string_abi_status,
        debug_option(readiness.runtime_registry_status),
        debug_option(readiness.registry_lookup_status),
        debug_option(readiness.reservation_status),
        debug_option(readiness.sizing_allocation_status),
        hex_option(readiness.live_registry_vmaddr),
        hex_option(readiness.runtime_script_class_vmaddr),
        hex_option(readiness.class_pointer_vmaddr),
        hex_option(readiness.handler_factory_vmaddr),
        hex_option(readiness.runtime_allocation_helper_vmaddr),
        readiness
            .allocation_size_bytes
            .map(|value| value.to_string())
            .unwrap_or_else(|| "<none>".to_owned()),
    )
}

fn script_command_readiness_poll_marker_line(
    report: &FeralScriptCommandReadinessPollReport,
    image_path: &Path,
) -> String {
    let Some(readiness) = report.final_readiness() else {
        return format!(
            "hook_script_command_readiness_poll status={:?} requested_attempts={} observed_attempts=0 ready=false image={} no_memory_patched=true",
            report.status,
            report.requested_attempts,
            image_path.display()
        );
    };
    format!(
        "hook_script_command_readiness_poll status={:?} requested_attempts={} observed_attempts={} final_attempt={} ready={} command={} final_status={:?} full_command={} slide={} image={} runtime_registry={} registry_lookup={} reservation={} sizing_allocation={} live_registry={} script_class_slot={} class_pointer={} handler_factory={} allocator={} allocation_size={} no_memory_patched=true",
        report.status,
        report.requested_attempts,
        report.attempts.len(),
        report.final_attempt().map(|attempt| attempt.attempt).unwrap_or(0),
        report.is_ready(),
        readiness.command_name,
        readiness.status,
        readiness.full_command,
        readiness.image_vmaddr_slide,
        image_path.display(),
        debug_option(readiness.runtime_registry_status),
        debug_option(readiness.registry_lookup_status),
        debug_option(readiness.reservation_status),
        debug_option(readiness.sizing_allocation_status),
        hex_option(readiness.live_registry_vmaddr),
        hex_option(readiness.runtime_script_class_vmaddr),
        hex_option(readiness.class_pointer_vmaddr),
        hex_option(readiness.handler_factory_vmaddr),
        hex_option(readiness.runtime_allocation_helper_vmaddr),
        readiness
            .allocation_size_bytes
            .map(|value| value.to_string())
            .unwrap_or_else(|| "<none>".to_owned()),
    )
}

fn debug_option<T: std::fmt::Debug>(value: Option<T>) -> String {
    value
        .map(|value| format!("{value:?}"))
        .unwrap_or_else(|| "<none>".to_owned())
}

fn hex_option(value: Option<u64>) -> String {
    value
        .map(|value| format!("0x{value:x}"))
        .unwrap_or_else(|| "<none>".to_owned())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacOsDyldImage {
    pub path: PathBuf,
    pub vmaddr_slide: i64,
}

#[cfg(target_os = "macos")]
pub fn current_process_dyld_images() -> Vec<MacOsDyldImage> {
    // Source basis: Apple SDK `mach-o/dyld.h` declares `_dyld_image_count`,
    // `_dyld_get_image_name`, and `_dyld_get_image_vmaddr_slide` for enumerating
    // images already loaded in the current process. This is read-only process
    // introspection; no patching happens here.
    let image_count = unsafe { _dyld_image_count() };
    let mut images = Vec::new();
    for index in 0..image_count {
        let name = unsafe { _dyld_get_image_name(index) };
        if name.is_null() {
            continue;
        }
        let path = unsafe { std::ffi::CStr::from_ptr(name) }
            .to_string_lossy()
            .into_owned();
        images.push(MacOsDyldImage {
            path: PathBuf::from(path),
            vmaddr_slide: unsafe { _dyld_get_image_vmaddr_slide(index) as i64 },
        });
    }
    images
}

#[cfg(not(target_os = "macos"))]
pub fn current_process_dyld_images() -> Vec<MacOsDyldImage> {
    Vec::new()
}

pub fn find_current_process_dyld_image(path: &Path) -> Option<MacOsDyldImage> {
    let requested = canonical_or_original(path);
    current_process_dyld_images()
        .into_iter()
        .find(|image| same_dyld_image_path(&image.path, &requested))
}

fn same_dyld_image_path(image_path: &Path, requested: &Path) -> bool {
    if image_path == requested {
        return true;
    }
    let image_canonical = canonical_or_original(image_path);
    if image_canonical == requested {
        return true;
    }
    image_path.file_name() == requested.file_name() && image_path.ends_with(requested)
}

fn canonical_or_original(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[derive(Debug, Clone)]
pub struct MacOsRuntime {
    runtime: EopRuntime<MacOsFeralBackend>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacOsRuntimeHookConfig {
    mode: MacOsRuntimeHookMode,
    report_path: Option<PathBuf>,
    game_binary_path: Option<PathBuf>,
    script_command_request: MacOsScriptCommandDiagnosticRequest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacOsScriptCommandDiagnosticRequest {
    lua_path: String,
    command_name: String,
    args: String,
}

impl MacOsScriptCommandDiagnosticRequest {
    pub fn default_set_script_counter_smoke() -> Self {
        Self {
            lua_path: FERAL_SCRIPT_READINESS_LUA_PATH.to_owned(),
            command_name: FERAL_SCRIPT_READINESS_ROUTE_COMMAND_NAME.to_owned(),
            args: FERAL_SCRIPT_READINESS_ARGS.to_owned(),
        }
    }

    pub fn script_command(command_name: impl Into<String>, args: impl Into<String>) -> Self {
        Self {
            lua_path: "M2TWEOP.scriptCommand".to_owned(),
            command_name: command_name.into(),
            args: args.into(),
        }
    }

    fn from_optional_script_command(
        command_name: Option<impl Into<String>>,
        args: Option<impl Into<String>>,
    ) -> Self {
        let command_name = command_name.map(Into::into).unwrap_or_default();
        let command_name = command_name.trim();
        if command_name.is_empty() {
            Self::default_set_script_counter_smoke()
        } else {
            Self::script_command(
                command_name.to_owned(),
                args.map(Into::into).unwrap_or_default(),
            )
        }
    }

    pub fn lua_path(&self) -> &str {
        &self.lua_path
    }

    pub fn command_name(&self) -> &str {
        &self.command_name
    }

    pub fn marker_command_name(&self) -> &str {
        if self.lua_path == FERAL_SCRIPT_READINESS_LUA_PATH
            && self.command_name == FERAL_SCRIPT_READINESS_ROUTE_COMMAND_NAME
        {
            FERAL_SCRIPT_READINESS_COMMAND_NAME
        } else {
            &self.command_name
        }
    }

    pub fn args(&self) -> &str {
        &self.args
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacOsRuntimeHookMode {
    Disabled,
    DryRun,
    RuntimeCheck,
    LiveNoopRestoreCheck,
    LiveDataSeamNoopRestoreCheck,
    LiveScriptCommandSmokeCheck,
    LiveRequestedRefused,
    UnknownRequestedRefused,
}

impl MacOsRuntimeHookConfig {
    pub fn disabled() -> Self {
        Self {
            mode: MacOsRuntimeHookMode::Disabled,
            report_path: None,
            game_binary_path: None,
            script_command_request:
                MacOsScriptCommandDiagnosticRequest::default_set_script_counter_smoke(),
        }
    }

    pub fn dry_run(report_path: impl Into<PathBuf>) -> Self {
        Self {
            mode: MacOsRuntimeHookMode::DryRun,
            report_path: Some(report_path.into()),
            game_binary_path: None,
            script_command_request:
                MacOsScriptCommandDiagnosticRequest::default_set_script_counter_smoke(),
        }
    }

    pub fn runtime_check(
        report_path: impl Into<PathBuf>,
        game_binary_path: Option<impl Into<PathBuf>>,
    ) -> Self {
        Self {
            mode: MacOsRuntimeHookMode::RuntimeCheck,
            report_path: Some(report_path.into()),
            game_binary_path: game_binary_path.map(Into::into),
            script_command_request:
                MacOsScriptCommandDiagnosticRequest::default_set_script_counter_smoke(),
        }
    }

    pub fn live_noop_restore_check(
        report_path: impl Into<PathBuf>,
        game_binary_path: Option<impl Into<PathBuf>>,
    ) -> Self {
        Self {
            mode: MacOsRuntimeHookMode::LiveNoopRestoreCheck,
            report_path: Some(report_path.into()),
            game_binary_path: game_binary_path.map(Into::into),
            script_command_request:
                MacOsScriptCommandDiagnosticRequest::default_set_script_counter_smoke(),
        }
    }

    pub fn live_data_seam_noop_restore_check(
        report_path: impl Into<PathBuf>,
        game_binary_path: Option<impl Into<PathBuf>>,
    ) -> Self {
        Self {
            mode: MacOsRuntimeHookMode::LiveDataSeamNoopRestoreCheck,
            report_path: Some(report_path.into()),
            game_binary_path: game_binary_path.map(Into::into),
            script_command_request:
                MacOsScriptCommandDiagnosticRequest::default_set_script_counter_smoke(),
        }
    }

    pub fn live_script_command_smoke_check(
        report_path: impl Into<PathBuf>,
        game_binary_path: Option<impl Into<PathBuf>>,
    ) -> Self {
        Self {
            mode: MacOsRuntimeHookMode::LiveScriptCommandSmokeCheck,
            report_path: Some(report_path.into()),
            game_binary_path: game_binary_path.map(Into::into),
            script_command_request:
                MacOsScriptCommandDiagnosticRequest::default_set_script_counter_smoke(),
        }
    }

    pub fn live_script_command_smoke_check_with_request(
        report_path: impl Into<PathBuf>,
        game_binary_path: Option<impl Into<PathBuf>>,
        script_command_request: MacOsScriptCommandDiagnosticRequest,
    ) -> Self {
        Self {
            mode: MacOsRuntimeHookMode::LiveScriptCommandSmokeCheck,
            report_path: Some(report_path.into()),
            game_binary_path: game_binary_path.map(Into::into),
            script_command_request,
        }
    }

    pub fn from_env() -> Self {
        Self::from_mode_report_game_binary_and_script_command(
            std::env::var_os(HOOK_MODE_ENV).and_then(|value| value.into_string().ok()),
            std::env::var_os(HOOK_REPORT_ENV).map(PathBuf::from),
            std::env::var_os(HOOK_GAME_BIN_ENV).map(PathBuf::from),
            std::env::var_os(HOOK_SCRIPT_COMMAND_ENV).and_then(|value| value.into_string().ok()),
            std::env::var_os(HOOK_SCRIPT_ARGS_ENV).and_then(|value| value.into_string().ok()),
        )
    }

    pub fn from_mode_and_report(
        mode: Option<impl AsRef<str>>,
        report_path: Option<PathBuf>,
    ) -> Self {
        Self::from_mode_report_and_game_binary(mode, report_path, None)
    }

    pub fn from_mode_report_and_game_binary(
        mode: Option<impl AsRef<str>>,
        report_path: Option<PathBuf>,
        game_binary_path: Option<PathBuf>,
    ) -> Self {
        Self::from_mode_report_game_binary_and_script_command(
            mode,
            report_path,
            game_binary_path,
            None::<String>,
            None::<String>,
        )
    }

    pub fn from_mode_report_game_binary_and_script_command(
        mode: Option<impl AsRef<str>>,
        report_path: Option<PathBuf>,
        game_binary_path: Option<PathBuf>,
        script_command_name: Option<impl Into<String>>,
        script_command_args: Option<impl Into<String>>,
    ) -> Self {
        let mode = mode
            .as_ref()
            .map(|value| value.as_ref().trim())
            .filter(|value| !value.is_empty())
            .map(|value| match value {
                "disabled" | "off" | "0" => MacOsRuntimeHookMode::Disabled,
                "dry-run" | "dry_run" => MacOsRuntimeHookMode::DryRun,
                "runtime-check" | "runtime_check" | "address-map-check" => {
                    MacOsRuntimeHookMode::RuntimeCheck
                }
                "live-noop-restore-check" | "live_noop_restore_check" => {
                    MacOsRuntimeHookMode::LiveNoopRestoreCheck
                }
                "live-data-seam-noop-restore-check" | "live_data_seam_noop_restore_check" => {
                    MacOsRuntimeHookMode::LiveDataSeamNoopRestoreCheck
                }
                "live-script-command-smoke-check" | "live_script_command_smoke_check" => {
                    MacOsRuntimeHookMode::LiveScriptCommandSmokeCheck
                }
                "live" | "enabled" | "1" => MacOsRuntimeHookMode::LiveRequestedRefused,
                _ => MacOsRuntimeHookMode::UnknownRequestedRefused,
            })
            .unwrap_or(MacOsRuntimeHookMode::Disabled);

        Self {
            mode,
            report_path,
            game_binary_path,
            script_command_request:
                MacOsScriptCommandDiagnosticRequest::from_optional_script_command(
                    script_command_name,
                    script_command_args,
                ),
        }
    }

    pub fn mode(&self) -> MacOsRuntimeHookMode {
        self.mode
    }

    pub fn report_path(&self) -> Option<&Path> {
        self.report_path.as_deref()
    }

    pub fn game_binary_path(&self) -> Option<&Path> {
        self.game_binary_path.as_deref()
    }

    pub fn script_command_request(&self) -> &MacOsScriptCommandDiagnosticRequest {
        &self.script_command_request
    }

    pub fn mode_token(&self) -> &'static str {
        match self.mode {
            MacOsRuntimeHookMode::Disabled => "disabled",
            MacOsRuntimeHookMode::DryRun => "dry-run",
            MacOsRuntimeHookMode::RuntimeCheck => "runtime-check",
            MacOsRuntimeHookMode::LiveNoopRestoreCheck => "live-noop-restore-check",
            MacOsRuntimeHookMode::LiveDataSeamNoopRestoreCheck => {
                "live-data-seam-noop-restore-check"
            }
            MacOsRuntimeHookMode::LiveScriptCommandSmokeCheck => "live-script-command-smoke-check",
            MacOsRuntimeHookMode::LiveRequestedRefused => "live-requested-refused",
            MacOsRuntimeHookMode::UnknownRequestedRefused => "unknown-requested-refused",
        }
    }

    pub fn status_token(&self) -> &'static str {
        match self.mode {
            MacOsRuntimeHookMode::Disabled => "disabled",
            MacOsRuntimeHookMode::DryRun => "ready_for_batched_launcher_check",
            MacOsRuntimeHookMode::RuntimeCheck => "address_mapping_check_requested",
            MacOsRuntimeHookMode::LiveNoopRestoreCheck => "live_noop_restore_requested",
            MacOsRuntimeHookMode::LiveDataSeamNoopRestoreCheck => {
                "live_data_seam_noop_restore_requested"
            }
            MacOsRuntimeHookMode::LiveScriptCommandSmokeCheck => {
                "live_script_command_smoke_requested"
            }
            MacOsRuntimeHookMode::LiveRequestedRefused => "live_requested_refused",
            MacOsRuntimeHookMode::UnknownRequestedRefused => "unknown_requested_refused",
        }
    }

    pub fn live_patching_enabled(&self) -> bool {
        self.mode == MacOsRuntimeHookMode::LiveNoopRestoreCheck
    }

    pub fn live_data_writes_enabled(&self) -> bool {
        self.mode == MacOsRuntimeHookMode::LiveDataSeamNoopRestoreCheck
    }

    pub fn live_script_command_calls_enabled(&self) -> bool {
        self.mode == MacOsRuntimeHookMode::LiveScriptCommandSmokeCheck
    }

    pub fn no_memory_patched(&self) -> bool {
        !self.live_patching_enabled()
            && !self.live_data_writes_enabled()
            && !self.live_script_command_calls_enabled()
    }
}

impl MacOsRuntime {
    pub fn new(mod_path: impl Into<PathBuf>, log_path: PathBuf) -> Self {
        Self {
            runtime: EopRuntime::with_backend(mod_path, MacOsFeralBackend::new(log_path)),
        }
    }

    pub fn from_feral_args(args: impl IntoIterator<Item = String>, log_path: PathBuf) -> Self {
        let mod_path = feral_mod_arg_from_args(args).unwrap_or_else(|| "<unknown>".to_owned());
        Self::new(mod_path, log_path)
    }

    pub fn runtime(&self) -> &EopRuntime<MacOsFeralBackend> {
        &self.runtime
    }

    pub fn runtime_mut(&mut self) -> &mut EopRuntime<MacOsFeralBackend> {
        &mut self.runtime
    }

    pub fn write_ready_marker(&self) -> std::io::Result<()> {
        self.write_ready_marker_with_hook_config(&MacOsRuntimeHookConfig::from_env())
    }

    pub fn write_ready_marker_with_hook_config(
        &self,
        hook_config: &MacOsRuntimeHookConfig,
    ) -> std::io::Result<()> {
        append_log_line(
            self.runtime.backend().log_path(),
            &format!(
                "runtime_ready name={} target={} mod={} plugin={} game_version={} backend=macos-feral",
                runtime_name(),
                runtime_target_triple(),
                self.runtime.mod_path().display(),
                self.runtime.plugin_path().display(),
                self.runtime.game_version(),
            ),
        )?;
        append_log_line(
            self.runtime.backend().log_path(),
            &format!(
                "hook_runtime mode={} status={} live_patching={} live_data_writes={} live_script_command_calls={} no_memory_patched={} report={} script_lua_path={} script_command={} script_args={} command_shim=0x{:x} console_shim=0x{:x}",
                hook_config.mode_token(),
                hook_config.status_token(),
                hook_config.live_patching_enabled(),
                hook_config.live_data_writes_enabled(),
                hook_config.live_script_command_calls_enabled(),
                hook_config.no_memory_patched(),
                hook_config
                    .report_path()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "<none>".to_owned()),
                hook_config.script_command_request().lua_path(),
                hook_config.script_command_request().command_name(),
                hook_config.script_command_request().args(),
                noop_command_registration_shim_vmaddr(),
                noop_console_table_registration_shim_vmaddr(),
            ),
        )?;
        if matches!(
            hook_config.mode(),
            MacOsRuntimeHookMode::RuntimeCheck
                | MacOsRuntimeHookMode::LiveNoopRestoreCheck
                | MacOsRuntimeHookMode::LiveDataSeamNoopRestoreCheck
                | MacOsRuntimeHookMode::LiveScriptCommandSmokeCheck
        ) {
            self.write_runtime_address_mapping_marker(hook_config)?;
        }
        Ok(())
    }

    fn write_runtime_address_mapping_marker(
        &self,
        hook_config: &MacOsRuntimeHookConfig,
    ) -> std::io::Result<()> {
        let log_path = self.runtime.backend().log_path();
        let Some(game_binary_path) = hook_config.game_binary_path() else {
            if hook_config.mode() == MacOsRuntimeHookMode::LiveNoopRestoreCheck {
                append_log_line(
                    log_path,
                    "hook_live_noop status=skipped reason=missing_game_binary",
                )?;
            }
            if hook_config.mode() == MacOsRuntimeHookMode::LiveDataSeamNoopRestoreCheck {
                append_log_line(
                    log_path,
                    "hook_catalog_data_noop status=skipped reason=missing_game_binary",
                )?;
            }
            if hook_config.mode() == MacOsRuntimeHookMode::LiveScriptCommandSmokeCheck {
                append_log_line(
                    log_path,
                    &format!(
                        "hook_script_command_smoke status=skipped reason=missing_game_binary command={} args={}",
                        hook_config.script_command_request().marker_command_name(),
                        hook_config.script_command_request().args()
                    ),
                )?;
            }
            return append_log_line(
                log_path,
                "hook_address_mapping status=missing_game_binary no_memory_patched=true",
            );
        };

        let bytes = match std::fs::read(game_binary_path) {
            Ok(bytes) => bytes,
            Err(error) => {
                if hook_config.mode() == MacOsRuntimeHookMode::LiveNoopRestoreCheck {
                    append_log_line(
                        log_path,
                        "hook_live_noop status=skipped reason=cannot_read_game_binary",
                    )?;
                }
                if hook_config.mode() == MacOsRuntimeHookMode::LiveDataSeamNoopRestoreCheck {
                    append_log_line(
                        log_path,
                        "hook_catalog_data_noop status=skipped reason=cannot_read_game_binary",
                    )?;
                }
                if hook_config.mode() == MacOsRuntimeHookMode::LiveScriptCommandSmokeCheck {
                    append_log_line(
                        log_path,
                        &format!(
                            "hook_script_command_smoke status=skipped reason=cannot_read_game_binary command={} args={}",
                            hook_config.script_command_request().marker_command_name(),
                            hook_config.script_command_request().args()
                        ),
                    )?;
                }
                return append_log_line(
                    log_path,
                    &format!(
                        "hook_address_mapping status=cannot_read_game_binary path={} error={} no_memory_patched=true",
                        game_binary_path.display(),
                        error
                    ),
                );
            }
        };
        let loaded_image = find_current_process_dyld_image(game_binary_path);
        if loaded_image.is_none() {
            self.write_script_command_readiness_skipped_marker(
                hook_config.script_command_request().marker_command_name(),
                "image_not_loaded",
                game_binary_path,
            )?;
        }

        let probe = MacOsHookProbe::from_bytes(&bytes);
        if probe.verdict() != MacOsHookProbeVerdict::ReadyForAddressMapping {
            if hook_config.mode() == MacOsRuntimeHookMode::LiveNoopRestoreCheck {
                append_log_line(
                    log_path,
                    "hook_live_noop status=skipped reason=static_probe_not_ready",
                )?;
            }
            if hook_config.mode() == MacOsRuntimeHookMode::LiveDataSeamNoopRestoreCheck {
                append_log_line(
                    log_path,
                    "hook_catalog_data_noop status=skipped reason=static_probe_not_ready",
                )?;
            }
            if hook_config.mode() == MacOsRuntimeHookMode::LiveScriptCommandSmokeCheck {
                append_log_line(
                    log_path,
                    &format!(
                        "hook_script_command_smoke status=skipped reason=static_probe_not_ready command={} args={}",
                        hook_config.script_command_request().marker_command_name(),
                        hook_config.script_command_request().args()
                    ),
                )?;
            }
            return append_log_line(
                log_path,
                &format!(
                    "hook_address_mapping status=static_probe_not_ready verdict={:?} path={} no_memory_patched=true",
                    probe.verdict(),
                    game_binary_path.display()
                ),
            );
        }

        let protection_plan = probe.feral_inline_patch_protection_plan(&bytes);
        self.write_inline_patch_protection_marker(&protection_plan)?;
        let data_seam_plan = probe.feral_catalog_data_seam_plan(&bytes);
        self.write_catalog_data_seam_marker(&data_seam_plan)?;
        if hook_config.mode() == MacOsRuntimeHookMode::LiveNoopRestoreCheck
            && protection_plan.status != FeralInlinePatchProtectionPlanStatus::ReadyForInlinePatch
        {
            return append_log_line(
                log_path,
                &format!(
                    "hook_live_noop status=skipped reason=inline_patch_protection status={:?} no_memory_patched=true",
                    protection_plan.status
                ),
            );
        }

        let Some(image) = loaded_image else {
            if hook_config.mode() == MacOsRuntimeHookMode::LiveNoopRestoreCheck {
                append_log_line(
                    log_path,
                    "hook_live_noop status=skipped reason=image_not_loaded",
                )?;
            }
            if hook_config.mode() == MacOsRuntimeHookMode::LiveDataSeamNoopRestoreCheck {
                append_log_line(
                    log_path,
                    "hook_catalog_data_noop status=skipped reason=image_not_loaded",
                )?;
            }
            if hook_config.mode() == MacOsRuntimeHookMode::LiveScriptCommandSmokeCheck {
                append_log_line(
                    log_path,
                    &format!(
                        "hook_script_command_smoke status=skipped reason=image_not_loaded command={} args={}",
                        hook_config.script_command_request().marker_command_name(),
                        hook_config.script_command_request().args()
                    ),
                )?;
            }
            append_log_line(
                log_path,
                &format!(
                    "hook_catalog_data_mapping status=image_not_loaded path={} no_memory_patched=true",
                    game_binary_path.display()
                ),
            )?;
            return append_log_line(
                log_path,
                &format!(
                    "hook_address_mapping status=image_not_loaded path={} no_memory_patched=true",
                    game_binary_path.display()
                ),
            );
        };

        let catalog_data_mapping_plan = unsafe {
            probe.feral_runtime_catalog_data_seam_plan_from_current_process(
                &bytes,
                image.vmaddr_slide,
            )
        };
        self.write_catalog_data_mapping_marker(&catalog_data_mapping_plan, &image.path)?;
        let script_readiness = probe
            .feral_script_command_current_process_readiness_plan_with_reader(
                &bytes,
                &catalog_data_mapping_plan,
                hook_config.script_command_request().lua_path(),
                hook_config.script_command_request().command_name(),
                hook_config.script_command_request().args(),
                |vmaddr, len| unsafe { read_current_process_memory_bytes(vmaddr, len) },
            );
        self.write_script_command_readiness_marker(&script_readiness, &image.path)?;
        if hook_config.mode() == MacOsRuntimeHookMode::LiveDataSeamNoopRestoreCheck {
            self.write_live_data_seam_noop_restore_marker(&catalog_data_mapping_plan)?;
        }

        let mapping_plan = unsafe {
            probe
                .feral_runtime_address_mapping_plan_from_current_process(&bytes, image.vmaddr_slide)
        };
        append_log_line(
            log_path,
            &format!(
                "hook_address_mapping status={:?} functions={} slide={} image={} no_memory_patched=true",
                mapping_plan.status,
                mapping_plan.function_mappings.len(),
                mapping_plan.image_vmaddr_slide,
                image.path.display()
            ),
        )?;
        for mapping in &mapping_plan.function_mappings {
            append_log_line(
                log_path,
                &format!(
                    "hook_address_mapping_function kind={:?} status={:?} static_target=0x{:x} runtime_target=0x{:x} static_return=0x{:x} runtime_return=0x{:x} overwrite_len={} runtime_trampoline_len={} no_memory_patched=true",
                    mapping.helper_kind,
                    mapping.status,
                    mapping.static_target_vmaddr,
                    mapping.runtime_target_vmaddr,
                    mapping.static_return_vmaddr,
                    mapping.runtime_return_vmaddr,
                    mapping.overwrite_len,
                    mapping.runtime_trampoline_bytes.len()
                ),
            )?;
        }
        if hook_config.mode() == MacOsRuntimeHookMode::LiveNoopRestoreCheck {
            self.write_live_noop_restore_marker(&mapping_plan)?;
        }
        if hook_config.mode() == MacOsRuntimeHookMode::RuntimeCheck {
            self.spawn_script_command_readiness_poll(
                probe,
                bytes,
                catalog_data_mapping_plan,
                image,
                hook_config.script_command_request().clone(),
            )?;
        } else if hook_config.mode() == MacOsRuntimeHookMode::LiveScriptCommandSmokeCheck {
            self.spawn_live_script_command_smoke_poll(
                probe,
                bytes,
                catalog_data_mapping_plan,
                image,
                hook_config.script_command_request().clone(),
            )?;
        }
        Ok(())
    }

    fn write_script_command_readiness_skipped_marker(
        &self,
        command_name: &str,
        reason: &str,
        game_binary_path: &Path,
    ) -> std::io::Result<()> {
        append_log_line(
            self.runtime.backend().log_path(),
            &format!(
                "hook_script_command_readiness command={} status=skipped reason={} path={} no_memory_patched=true",
                command_name,
                reason,
                game_binary_path.display()
            ),
        )
    }

    fn write_script_command_readiness_marker(
        &self,
        readiness: &FeralScriptCommandCurrentProcessReadinessPlan,
        image_path: &Path,
    ) -> std::io::Result<()> {
        append_log_line(
            self.runtime.backend().log_path(),
            &script_command_readiness_marker_line(readiness, image_path),
        )
    }

    fn spawn_script_command_readiness_poll(
        &self,
        probe: MacOsHookProbe,
        bytes: Vec<u8>,
        catalog_data_mapping_plan: FeralRuntimeCatalogDataSeamPlan,
        image: MacOsDyldImage,
        request: MacOsScriptCommandDiagnosticRequest,
    ) -> std::io::Result<()> {
        let log_path = self.runtime.backend().log_path().to_path_buf();
        let spawn_error_log_path = log_path.clone();
        let spawn_result = std::thread::Builder::new()
            .name("m2tweop-script-readiness-poll".to_owned())
            .spawn(move || {
                // The first load marker is emitted from dyld/mod-init time. At
                // that point the Feral script registry can still be empty, so
                // runtime-check mode samples it asynchronously without blocking
                // game initialization and without calling allocator/factory code.
                let report = poll_feral_script_command_current_process_readiness(
                    FERAL_SCRIPT_READINESS_POLL_ATTEMPTS,
                    |_attempt| {
                        probe.feral_script_command_current_process_readiness_plan_with_reader(
                            &bytes,
                            &catalog_data_mapping_plan,
                            request.lua_path(),
                            request.command_name(),
                            request.args(),
                            |vmaddr, len| unsafe { read_current_process_memory_bytes(vmaddr, len) },
                        )
                    },
                    |_attempt| {
                        std::thread::sleep(std::time::Duration::from_millis(
                            FERAL_SCRIPT_READINESS_POLL_INTERVAL_MS,
                        ));
                    },
                );
                let _ = append_log_line(
                    &log_path,
                    &script_command_readiness_poll_marker_line(&report, &image.path),
                );
            });

        if let Err(error) = spawn_result {
            return append_log_line(
                &spawn_error_log_path,
                &format!(
                    "hook_script_command_readiness_poll status=spawn_failed error={} no_memory_patched=true",
                    error
                ),
            );
        }

        Ok(())
    }

    fn spawn_live_script_command_smoke_poll(
        &self,
        probe: MacOsHookProbe,
        bytes: Vec<u8>,
        catalog_data_mapping_plan: FeralRuntimeCatalogDataSeamPlan,
        image: MacOsDyldImage,
        request: MacOsScriptCommandDiagnosticRequest,
    ) -> std::io::Result<()> {
        let log_path = self.runtime.backend().log_path().to_path_buf();
        let spawn_error_log_path = log_path.clone();
        let spawn_result = std::thread::Builder::new()
            .name("m2tweop-script-smoke-poll".to_owned())
            .spawn(move || {
                // Source basis: upstream `gameHelpers::scriptCommand` looks up
                // the command class, builds a `fakeTextInput`, calls the factory
                // at `scriptClass + 4`, then invokes vtable slot 0
                // (M2TWEOP Code/M2TWEOP library/types/gameHelpers.cpp:488-529).
                // The smoke gate waits for the same read-only readiness proof
                // as runtime-check mode before making exactly one guarded native
                // invocation.
                let report = poll_feral_script_command_current_process_readiness(
                    FERAL_SCRIPT_READINESS_POLL_ATTEMPTS,
                    |_attempt| {
                        probe.feral_script_command_current_process_readiness_plan_with_reader(
                            &bytes,
                            &catalog_data_mapping_plan,
                            request.lua_path(),
                            request.command_name(),
                            request.args(),
                            |vmaddr, len| unsafe { read_current_process_memory_bytes(vmaddr, len) },
                        )
                    },
                    |_attempt| {
                        std::thread::sleep(std::time::Duration::from_millis(
                            FERAL_SCRIPT_READINESS_POLL_INTERVAL_MS,
                        ));
                    },
                );
                let _ = append_log_line(
                    &log_path,
                    &script_command_readiness_poll_marker_line(&report, &image.path),
                );
                let Some(readiness) = report.final_readiness() else {
                    let _ = append_log_line(
                        &log_path,
                        "hook_script_command_smoke status=skipped reason=no_readiness_attempts no_process_memory_written=true no_memory_patched=true",
                    );
                    return;
                };
                if !report.is_ready() {
                    let _ = append_log_line(
                        &log_path,
                        &format!(
                            "hook_script_command_smoke status=skipped reason=readiness_timeout final_status={:?} observed_attempts={} no_process_memory_written=true no_memory_patched=true",
                            readiness.status,
                            report.attempts.len()
                        ),
                    );
                    return;
                }

                match unsafe {
                    execute_current_process_live_script_command_smoke(
                        &probe,
                        &bytes,
                        &catalog_data_mapping_plan,
                        &request,
                        readiness,
                    )
                } {
                    Ok(invocation_report) => {
                        let _ = append_log_line(
                            &log_path,
                            &format!(
                                "hook_script_command_smoke status=executed report_status={:?} command={} allocations_written={} total_written_bytes={} object={} memory_written=true native_called=true no_memory_patched=false no_code_patched=true",
                                invocation_report.status,
                                invocation_report.command_name,
                                invocation_report.allocations_written,
                                invocation_report.total_written_bytes,
                                hex_option(invocation_report.object_vmaddr)
                            ),
                        );
                    }
                    Err(error) => {
                        let _ = append_log_line(
                            &log_path,
                            &format!(
                                "hook_script_command_smoke status=failed error={:?} memory_written=unknown native_called=unknown no_memory_patched=false no_code_patched=true",
                                error
                            ),
                        );
                    }
                }
            });

        if let Err(error) = spawn_result {
            return append_log_line(
                &spawn_error_log_path,
                &format!(
                    "hook_script_command_smoke status=spawn_failed error={} no_process_memory_written=true no_memory_patched=true",
                    error
                ),
            );
        }

        Ok(())
    }

    fn write_catalog_data_mapping_marker(
        &self,
        data_mapping_plan: &FeralRuntimeCatalogDataSeamPlan,
        image_path: &Path,
    ) -> std::io::Result<()> {
        let log_path = self.runtime.backend().log_path();
        append_log_line(
            log_path,
            &format!(
                "hook_catalog_data_mapping status={:?} targets={} slide={} image={} no_memory_patched=true",
                data_mapping_plan.status,
                data_mapping_plan.target_mappings.len(),
                data_mapping_plan.image_vmaddr_slide,
                image_path.display()
            ),
        )?;
        for mapping in &data_mapping_plan.target_mappings {
            append_log_line(
                log_path,
                &format!(
                    "hook_catalog_data_mapping_target command={} kind={:?} static_vmaddr=0x{:x} runtime_vmaddr=0x{:x} read_len={} observed_len={} segment={} maxprot={} initprot={} status={:?} no_memory_patched=true",
                    mapping.command_name,
                    mapping.kind,
                    mapping.static_vmaddr,
                    mapping.runtime_vmaddr,
                    mapping.read_len,
                    mapping.observed_live_bytes.len(),
                    mapping.static_segment_name.as_deref().unwrap_or("<missing>"),
                    mapping
                        .static_segment_max_protection
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| "<missing>".to_owned()),
                    mapping
                        .static_segment_initial_protection
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| "<missing>".to_owned()),
                    mapping.status
                ),
            )?;
        }
        Ok(())
    }

    fn write_catalog_data_seam_marker(
        &self,
        data_seam_plan: &FeralCatalogDataSeamPlan,
    ) -> std::io::Result<()> {
        let log_path = self.runtime.backend().log_path();
        append_log_line(
            log_path,
            &format!(
                "hook_catalog_data_seam status={:?} targets={} no_memory_patched=true",
                data_seam_plan.status,
                data_seam_plan.targets.len()
            ),
        )?;
        for target in &data_seam_plan.targets {
            append_log_line(
                log_path,
                &format!(
                    "hook_catalog_data_seam_target command={} kind={:?} static_vmaddr=0x{:x} segment={} maxprot={} initprot={} status={:?} no_memory_patched=true",
                    target.command_name,
                    target.kind,
                    target.static_vmaddr,
                    target.segment_name.as_deref().unwrap_or("<missing>"),
                    target
                        .segment_max_protection
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| "<missing>".to_owned()),
                    target
                        .segment_initial_protection
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| "<missing>".to_owned()),
                    target.status
                ),
            )?;
        }
        Ok(())
    }

    fn write_inline_patch_protection_marker(
        &self,
        protection_plan: &FeralInlinePatchProtectionPlan,
    ) -> std::io::Result<()> {
        let log_path = self.runtime.backend().log_path();
        append_log_line(
            log_path,
            &format!(
                "hook_inline_patch_protection status={:?} targets={} no_memory_patched=true",
                protection_plan.status,
                protection_plan.function_targets.len()
            ),
        )?;
        for target in &protection_plan.function_targets {
            append_log_line(
                log_path,
                &format!(
                    "hook_inline_patch_protection_function kind={:?} target=0x{:x} segment={} maxprot={} initprot={} status={:?} no_memory_patched=true",
                    target.helper_kind,
                    target.target_vmaddr,
                    target.segment_name.as_deref().unwrap_or("<missing>"),
                    target
                        .segment_max_protection
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| "<missing>".to_owned()),
                    target
                        .segment_initial_protection
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| "<missing>".to_owned()),
                    target.status
                ),
            )?;
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn write_live_data_seam_noop_restore_marker(
        &self,
        data_mapping_plan: &FeralRuntimeCatalogDataSeamPlan,
    ) -> std::io::Result<()> {
        let log_path = self.runtime.backend().log_path();
        if data_mapping_plan.status
            != FeralRuntimeCatalogDataSeamStatus::ReadyForGuardedDataSeamValidation
        {
            return append_log_line(
                log_path,
                &format!(
                    "hook_catalog_data_noop status=skipped reason=data_mapping_not_ready mapping_status={:?} no_memory_patched=true",
                    data_mapping_plan.status
                ),
            );
        }

        let write_plan = data_mapping_plan.guarded_noop_write_plan(1);
        if write_plan.status != FeralDataSeamGuardedWritePlanStatus::ReadyForGuardedNoopWrite {
            return append_log_line(
                log_path,
                &format!(
                    "hook_catalog_data_noop status=skipped reason=write_plan_not_ready plan_status={:?} no_memory_patched=true",
                    write_plan.status
                ),
            );
        }

        match unsafe { execute_current_process_data_seam_noop_write_plan(&write_plan) } {
            Ok(report) => {
                append_log_line(
                    log_path,
                    &format!(
                        "hook_catalog_data_noop status=restored targets_written={} targets_restored={} memory_patched=true",
                        report.targets_written, report.targets_restored
                    ),
                )?;
                for target in &report.target_reports {
                    append_log_line(
                        log_path,
                        &format!(
                            "hook_catalog_data_noop_target command={} kind={:?} static_vmaddr=0x{:x} runtime_vmaddr=0x{:x} write_len={} memory_restored=true",
                            target.command_name,
                            target.kind,
                            target.static_vmaddr,
                            target.runtime_vmaddr,
                            target.write_len
                        ),
                    )?;
                }
                Ok(())
            }
            Err(error) => append_log_line(
                log_path,
                &format!(
                    "hook_catalog_data_noop status=failed error={:?} memory_restored=best_effort",
                    error
                ),
            ),
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn write_live_data_seam_noop_restore_marker(
        &self,
        _data_mapping_plan: &FeralRuntimeCatalogDataSeamPlan,
    ) -> std::io::Result<()> {
        append_log_line(
            self.runtime.backend().log_path(),
            "hook_catalog_data_noop status=skipped reason=unsupported_platform",
        )
    }

    #[cfg(target_os = "macos")]
    fn write_live_noop_restore_marker(
        &self,
        mapping_plan: &FeralRuntimeAddressMappingPlan,
    ) -> std::io::Result<()> {
        let log_path = self.runtime.backend().log_path();
        if mapping_plan.status != FeralRuntimeAddressMappingStatus::ReadyForGuardedRuntimeInstall {
            return append_log_line(
                log_path,
                &format!(
                    "hook_live_noop status=skipped reason=address_mapping_not_ready mapping_status={:?}",
                    mapping_plan.status
                ),
            );
        }

        match unsafe { FeralRuntimeGuardedHookHarness::install(mapping_plan) } {
            Ok(harness) => {
                append_log_line(
                    log_path,
                    &format!(
                        "hook_live_noop status=installed patches={} call_throughs={} memory_patched=true",
                        harness.installed_patch_count(),
                        harness.call_through_targets().len()
                    ),
                )?;
                drop(harness);
                append_log_line(
                    log_path,
                    "hook_live_noop status=restored memory_restored=true",
                )
            }
            Err(error) => append_log_line(
                log_path,
                &format!(
                    "hook_live_noop status=install_failed error={:?} memory_restored=best_effort",
                    error
                ),
            ),
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn write_live_noop_restore_marker(
        &self,
        _mapping_plan: &FeralRuntimeAddressMappingPlan,
    ) -> std::io::Result<()> {
        append_log_line(
            self.runtime.backend().log_path(),
            "hook_live_noop status=skipped reason=unsupported_platform",
        )
    }
}

fn load_marker_path() -> PathBuf {
    std::env::var_os(LOG_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_LOG))
}

fn write_load_marker(path: PathBuf) -> std::io::Result<()> {
    write_load_marker_from_args(path, std::env::args())
}

fn macho_architecture(bytes: &[u8]) -> ProcessArchitecture {
    // Source: Apple SDK `mach-o/loader.h` defines `MH_MAGIC_64 = 0xfeedfacf`
    // and `mach/machine.h` defines CPU_TYPE_X86_64/ARM64 as ABI64 cputypes.
    if bytes.len() < 8 || &bytes[0..4] != MH_MAGIC_64_LE {
        return ProcessArchitecture::Unknown;
    }
    let cputype = &bytes[4..8];
    if cputype == CPU_TYPE_X86_64_LE {
        ProcessArchitecture::X86_64
    } else if cputype == CPU_TYPE_ARM64_LE {
        ProcessArchitecture::Arm64
    } else {
        ProcessArchitecture::Unknown
    }
}

fn macho_segments(bytes: &[u8]) -> Vec<MachOSegment> {
    // Source: Apple SDK `mach-o/loader.h` defines `mach_header_64`,
    // `load_command`, `segment_command_64`, and `LC_SEGMENT_64`.
    // These fixed-width little-endian fields are enough to map string anchor
    // file offsets into unslid VM addresses for the installed Feral x86_64 PIE.
    if bytes.len() < MACH_HEADER_64_SIZE || &bytes[0..4] != MH_MAGIC_64_LE {
        return Vec::new();
    }

    let Some(ncmds) = read_u32_le(bytes, 16) else {
        return Vec::new();
    };

    let mut command_offset = MACH_HEADER_64_SIZE;
    let mut segments = Vec::new();

    for _ in 0..ncmds {
        if command_offset + LOAD_COMMAND_SIZE > bytes.len() {
            break;
        }

        let Some(cmd) = read_u32_le(bytes, command_offset) else {
            break;
        };
        let Some(cmdsize) = read_u32_le(bytes, command_offset + 4).map(|size| size as usize) else {
            break;
        };

        if cmdsize < LOAD_COMMAND_SIZE || command_offset + cmdsize > bytes.len() {
            break;
        }

        if cmd == LC_SEGMENT_64 && cmdsize >= SEGMENT_COMMAND_64_SIZE {
            if let (Some(vmaddr), Some(vmsize), Some(fileoff), Some(filesize)) = (
                read_u64_le(bytes, command_offset + 24),
                read_u64_le(bytes, command_offset + 32),
                read_u64_le(bytes, command_offset + 40),
                read_u64_le(bytes, command_offset + 48),
            ) {
                segments.push(MachOSegment {
                    segname: fixed_cstr(bytes, command_offset + 8, 16),
                    vmaddr,
                    vmsize,
                    fileoff,
                    filesize,
                    maxprot: read_i32_le(bytes, command_offset + 56).unwrap_or(0),
                    initprot: read_i32_le(bytes, command_offset + 60).unwrap_or(0),
                });
            }
        }

        command_offset += cmdsize;
    }

    segments
}

fn macho_sections(bytes: &[u8]) -> Vec<MachOSection> {
    // Source: Apple SDK `mach-o/loader.h` defines `section_64` immediately
    // after each `segment_command_64` when `nsects > 0`.
    if bytes.len() < MACH_HEADER_64_SIZE || &bytes[0..4] != MH_MAGIC_64_LE {
        return Vec::new();
    }

    let Some(ncmds) = read_u32_le(bytes, 16) else {
        return Vec::new();
    };

    let mut command_offset = MACH_HEADER_64_SIZE;
    let mut sections = Vec::new();

    for _ in 0..ncmds {
        if command_offset + LOAD_COMMAND_SIZE > bytes.len() {
            break;
        }

        let Some(cmd) = read_u32_le(bytes, command_offset) else {
            break;
        };
        let Some(cmdsize) = read_u32_le(bytes, command_offset + 4).map(|size| size as usize) else {
            break;
        };

        if cmdsize < LOAD_COMMAND_SIZE || command_offset + cmdsize > bytes.len() {
            break;
        }

        if cmd == LC_SEGMENT_64 && cmdsize >= SEGMENT_COMMAND_64_SIZE {
            let nsects = read_u32_le(bytes, command_offset + 64).unwrap_or(0) as usize;
            let mut section_offset = command_offset + SEGMENT_COMMAND_64_SIZE;
            for _ in 0..nsects {
                if section_offset + SECTION_64_SIZE > command_offset + cmdsize {
                    break;
                }
                if section_offset + SECTION_64_SIZE > bytes.len() {
                    break;
                }

                let sectname = fixed_cstr(bytes, section_offset, 16);
                let segname = fixed_cstr(bytes, section_offset + 16, 16);
                let Some(addr) = read_u64_le(bytes, section_offset + 32) else {
                    break;
                };
                let Some(size) = read_u64_le(bytes, section_offset + 40) else {
                    break;
                };
                let Some(offset) =
                    read_u32_le(bytes, section_offset + 48).map(|value| value as usize)
                else {
                    break;
                };
                let flags = read_u32_le(bytes, section_offset + 64).unwrap_or(0);

                sections.push(MachOSection {
                    sectname,
                    segname,
                    addr,
                    size,
                    offset,
                    flags,
                });

                section_offset += SECTION_64_SIZE;
            }
        }

        command_offset += cmdsize;
    }

    sections
}

fn macho_instruction_scan_sections(bytes: &[u8], segments: &[MachOSegment]) -> Vec<MachOSection> {
    let sections = macho_sections(bytes);
    if sections.iter().any(MachOSection::contains_instructions) {
        return sections;
    }

    // Some synthetic tests carry segment commands only. Treat the file-backed
    // `__TEXT` segment as a coarse `__text` instruction region so ABI-scanning
    // logic can be unit-tested without fabricating full section commands.
    segments
        .iter()
        .filter(|segment| segment.segname == "__TEXT" && segment.filesize != 0)
        .filter_map(|segment| {
            let offset = usize::try_from(segment.fileoff).ok()?;
            let file_size = usize::try_from(segment.filesize).ok()?;
            let end = offset.checked_add(file_size)?;
            bytes.get(offset..end)?;
            Some(MachOSection {
                sectname: "__text".to_owned(),
                segname: "__TEXT".to_owned(),
                addr: segment.vmaddr,
                size: segment.filesize,
                offset,
                flags: S_ATTR_SOME_INSTRUCTIONS,
            })
        })
        .collect()
}

fn macho_function_starts(bytes: &[u8], segments: &[MachOSegment]) -> Vec<u64> {
    // Source: Apple SDK `mach-o/loader.h` defines `LC_FUNCTION_STARTS` as a
    // compressed table and stores it in a `linkedit_data_command`. The payload
    // is ULEB128 deltas from the `__TEXT` segment base in current Apple Mach-O
    // tooling; we verify that assumption against the installed Feral binary by
    // matching the first decoded value to `__TEXT,__text`.
    if bytes.len() < MACH_HEADER_64_SIZE || &bytes[0..4] != MH_MAGIC_64_LE {
        return Vec::new();
    }

    let Some(text_vmaddr) = segments
        .iter()
        .find(|segment| segment.segname == "__TEXT")
        .map(|segment| segment.vmaddr)
    else {
        return Vec::new();
    };

    let Some(ncmds) = read_u32_le(bytes, 16) else {
        return Vec::new();
    };

    let mut command_offset = MACH_HEADER_64_SIZE;
    for _ in 0..ncmds {
        if command_offset + LOAD_COMMAND_SIZE > bytes.len() {
            break;
        }

        let Some(cmd) = read_u32_le(bytes, command_offset) else {
            break;
        };
        let Some(cmdsize) = read_u32_le(bytes, command_offset + 4).map(|size| size as usize) else {
            break;
        };

        if cmdsize < LOAD_COMMAND_SIZE || command_offset + cmdsize > bytes.len() {
            break;
        }

        if cmd == LC_FUNCTION_STARTS && cmdsize >= LINKEDIT_DATA_COMMAND_SIZE {
            let Some(dataoff) = read_u32_le(bytes, command_offset + 8).map(|value| value as usize)
            else {
                break;
            };
            let Some(datasize) =
                read_u32_le(bytes, command_offset + 12).map(|value| value as usize)
            else {
                break;
            };
            let Some(data_end) = dataoff.checked_add(datasize) else {
                break;
            };
            let Some(data) = bytes.get(dataoff..data_end) else {
                break;
            };
            return decode_function_starts(text_vmaddr, data);
        }

        command_offset += cmdsize;
    }

    Vec::new()
}

fn decode_function_starts(text_vmaddr: u64, data: &[u8]) -> Vec<u64> {
    let mut starts = Vec::new();
    let mut index = 0usize;
    let mut current_offset = 0u64;

    while index < data.len() {
        let Some((delta, next_index)) = read_uleb128(data, index) else {
            break;
        };
        index = next_index;
        if delta == 0 {
            break;
        }
        let Some(next_offset) = current_offset.checked_add(delta) else {
            break;
        };
        current_offset = next_offset;
        let Some(vmaddr) = text_vmaddr.checked_add(current_offset) else {
            break;
        };
        starts.push(vmaddr);
    }

    starts
}

fn scan_anchors(
    bytes: &[u8],
    segments: &[MachOSegment],
    sections: &[MachOSection],
    function_starts: &[u64],
    anchors: &'static [&'static str],
) -> Vec<HookAnchor> {
    anchors
        .iter()
        .map(|&name| {
            let file_offset = find_bytes(bytes, name.as_bytes());
            HookAnchor {
                name,
                present: file_offset.is_some(),
                file_offset,
                unslid_vmaddr: file_offset
                    .and_then(|offset| file_offset_to_vmaddr(segments, offset)),
                rip_relative_xrefs: file_offset
                    .and_then(|offset| file_offset_to_vmaddr(segments, offset))
                    .map(|vmaddr| {
                        rip_relative_xrefs_to_vmaddr(bytes, sections, function_starts, vmaddr)
                    })
                    .unwrap_or_default(),
            }
        })
        .collect()
}

fn rip_relative_xrefs_to_vmaddr(
    bytes: &[u8],
    sections: &[MachOSection],
    function_starts: &[u64],
    target_vmaddr: u64,
) -> Vec<RipRelativeXref> {
    let mut xrefs = Vec::new();
    for section in sections
        .iter()
        .filter(|section| section.contains_instructions())
    {
        let Some(size) = usize::try_from(section.size).ok() else {
            continue;
        };
        let Some(end) = section.offset.checked_add(size) else {
            continue;
        };
        let Some(section_bytes) = bytes.get(section.offset..end) else {
            continue;
        };

        for (index, window) in section_bytes.windows(4).enumerate() {
            let displacement = i32::from_le_bytes(window.try_into().expect("window is 4 bytes"));
            let displacement_file_offset = section.offset + index;
            let displacement_vmaddr = section.addr + index as u64;
            let candidate_target = displacement_vmaddr as i128 + 4 + i128::from(displacement);
            if candidate_target == i128::from(target_vmaddr) {
                let (function_start_vmaddr, next_function_start_vmaddr, offset_from_function_start) =
                    function_context(function_starts, displacement_vmaddr);
                let instruction =
                    classify_rip_relative_instruction(bytes, section, displacement_file_offset);
                let nearby_relative_calls = nearby_relative_calls_after_xref(
                    bytes,
                    sections,
                    section,
                    function_starts,
                    instruction.as_ref(),
                    function_start_vmaddr,
                    next_function_start_vmaddr,
                );
                xrefs.push(RipRelativeXref {
                    source_section: section.display_name(),
                    displacement_file_offset,
                    displacement_vmaddr,
                    instruction,
                    nearby_relative_calls,
                    function_start_vmaddr,
                    next_function_start_vmaddr,
                    offset_from_function_start,
                });
                if xrefs.len() >= MAX_RIP_XREFS_PER_ANCHOR {
                    return xrefs;
                }
            }
        }
    }
    xrefs
}

fn function_context(
    function_starts: &[u64],
    vmaddr: u64,
) -> (Option<u64>, Option<u64>, Option<u64>) {
    let end_index = function_starts.partition_point(|start| *start <= vmaddr);
    if end_index == 0 {
        return (None, function_starts.first().copied(), None);
    }
    let start = function_starts[end_index - 1];
    let next = function_starts.get(end_index).copied();
    (Some(start), next, vmaddr.checked_sub(start))
}

fn classify_rip_relative_instruction(
    bytes: &[u8],
    section: &MachOSection,
    displacement_file_offset: usize,
) -> Option<RipRelativeInstruction> {
    // Source: Intel SDM Vol. 2A instruction-format tables define ModR/M byte
    // layout and 64-bit RIP-relative addressing. In 64-bit mode, ModR/M
    // `mod = 00b` and `r/m = 101b` means the following disp32 is relative to
    // the next instruction's RIP. This recognizer intentionally covers only
    // common single-byte-opcode forms seen in the Feral binary; unknown forms
    // remain unclassified instead of being guessed.
    let section_end = section
        .offset
        .checked_add(usize::try_from(section.size).ok()?)?;
    if displacement_file_offset < section.offset || displacement_file_offset + 4 > section_end {
        return None;
    }

    let search_start = displacement_file_offset
        .saturating_sub(15)
        .max(section.offset);
    for start in search_start..displacement_file_offset {
        if let Some(instruction) =
            parse_rip_relative_instruction_at(bytes, section, start, displacement_file_offset)
        {
            return Some(instruction);
        }
    }
    None
}

fn parse_rip_relative_instruction_at(
    bytes: &[u8],
    section: &MachOSection,
    start_file_offset: usize,
    displacement_file_offset: usize,
) -> Option<RipRelativeInstruction> {
    let mut cursor = start_file_offset;
    let mut rex = None::<u8>;

    while cursor < displacement_file_offset {
        let byte = *bytes.get(cursor)?;
        if is_legacy_x86_prefix(byte) {
            cursor += 1;
        } else if is_rex_prefix(byte) {
            rex = Some(byte);
            cursor += 1;
        } else {
            break;
        }
    }

    let opcode = *bytes.get(cursor)?;
    cursor += 1;
    let (kind, immediate_len) = match opcode {
        0x8d => (RipRelativeInstructionKind::Lea, 0usize),
        0x8b => (RipRelativeInstructionKind::MovLoad, 0),
        0x89 => (RipRelativeInstructionKind::MovStore, 0),
        0x39 | 0x3b => (RipRelativeInstructionKind::Compare, 0),
        0x80 | 0x83 => (RipRelativeInstructionKind::GroupWithImmediate, 1),
        0x81 | 0xc7 => (RipRelativeInstructionKind::GroupWithImmediate, 4),
        0xff => (RipRelativeInstructionKind::IndirectGroup, 0),
        _ => return None,
    };

    let modrm = *bytes.get(cursor)?;
    cursor += 1;
    let mode = modrm >> 6;
    let rm = modrm & 0b111;
    if mode != 0 || rm != 0b101 {
        return None;
    }

    if cursor != displacement_file_offset {
        return None;
    }

    let instruction_end = displacement_file_offset
        .checked_add(4)?
        .checked_add(immediate_len)?;
    bytes.get(start_file_offset..instruction_end)?;
    let start_vmaddr = section
        .addr
        .checked_add((start_file_offset - section.offset) as u64)?;
    let opcode_bytes = bytes
        .get(start_file_offset..displacement_file_offset)?
        .to_vec();
    let reg_operand = register_operand_name(rex, modrm, opcode, kind);

    Some(RipRelativeInstruction {
        kind,
        start_file_offset,
        start_vmaddr,
        length: instruction_end - start_file_offset,
        reg_operand,
        opcode_bytes,
    })
}

fn is_legacy_x86_prefix(byte: u8) -> bool {
    matches!(
        byte,
        0x66 | 0x67 | 0xf2 | 0xf3 | 0x2e | 0x36 | 0x3e | 0x26 | 0x64 | 0x65
    )
}

fn is_rex_prefix(byte: u8) -> bool {
    (0x40..=0x4f).contains(&byte)
}

fn register_operand_name(
    rex: Option<u8>,
    modrm: u8,
    opcode: u8,
    kind: RipRelativeInstructionKind,
) -> Option<String> {
    match kind {
        RipRelativeInstructionKind::Lea
        | RipRelativeInstructionKind::MovLoad
        | RipRelativeInstructionKind::MovStore
        | RipRelativeInstructionKind::Compare => {
            let rex_r = rex.map(|value| (value >> 2) & 1).unwrap_or(0);
            let reg = usize::from(((modrm >> 3) & 0b111) | (rex_r << 3));
            let width64 = rex.map(|value| value & 0b1000 != 0).unwrap_or(false);
            Some(gpr_name(reg, width64 || opcode == 0x8d).to_owned())
        }
        RipRelativeInstructionKind::GroupWithImmediate
        | RipRelativeInstructionKind::IndirectGroup => None,
    }
}

fn gpr_name(index: usize, width64: bool) -> &'static str {
    const GPR64: [&str; 16] = [
        "rax", "rcx", "rdx", "rbx", "rsp", "rbp", "rsi", "rdi", "r8", "r9", "r10", "r11", "r12",
        "r13", "r14", "r15",
    ];
    const GPR32: [&str; 16] = [
        "eax", "ecx", "edx", "ebx", "esp", "ebp", "esi", "edi", "r8d", "r9d", "r10d", "r11d",
        "r12d", "r13d", "r14d", "r15d",
    ];
    if width64 {
        GPR64.get(index).copied().unwrap_or("unknown")
    } else {
        GPR32.get(index).copied().unwrap_or("unknown")
    }
}

fn nearby_relative_calls_after_xref(
    bytes: &[u8],
    sections: &[MachOSection],
    section: &MachOSection,
    function_starts: &[u64],
    instruction: Option<&RipRelativeInstruction>,
    function_start_vmaddr: Option<u64>,
    next_function_start_vmaddr: Option<u64>,
) -> Vec<RelativeCall> {
    // Source: Intel SDM Vol. 2B documents near CALL rel32 (`E8 cd`) as a
    // signed displacement relative to the next instruction. We only scan after
    // a classified RIP-relative xref, bounded by the current function range and
    // a small window, to avoid treating unrelated code bytes as evidence.
    let Some(instruction) = instruction else {
        return Vec::new();
    };
    let Some(scan_start) = instruction
        .start_file_offset
        .checked_add(instruction.length)
    else {
        return Vec::new();
    };
    let section_size = match usize::try_from(section.size) {
        Ok(value) => value,
        Err(_) => return Vec::new(),
    };
    let Some(section_end) = section.offset.checked_add(section_size) else {
        return Vec::new();
    };
    let window_end = scan_start
        .saturating_add(NEARBY_CALL_SCAN_BYTES)
        .min(section_end);
    let function_end = next_function_start_vmaddr
        .and_then(|vmaddr| vmaddr_to_file_offset(section, vmaddr))
        .unwrap_or(section_end)
        .min(section_end);
    let scan_end = window_end.min(function_end);
    if scan_start >= scan_end {
        return Vec::new();
    }

    let mut calls = Vec::new();
    for call_file_offset in scan_start..scan_end.saturating_sub(4) {
        if bytes.get(call_file_offset) != Some(&0xe8) {
            continue;
        }
        let Some(displacement) = read_i32_le(bytes, call_file_offset + 1) else {
            continue;
        };
        let Some(call_vmaddr) = file_offset_to_vmaddr_in_section(section, call_file_offset) else {
            continue;
        };
        let target = i128::from(call_vmaddr) + 5 + i128::from(displacement);
        if target < 0 || target > i128::from(u64::MAX) {
            continue;
        }
        let target_vmaddr = target as u64;
        let (target_function_start_vmaddr, target_next_function_start_vmaddr, _) =
            function_context(function_starts, target_vmaddr);
        let direct_argument_xrefs = direct_argument_xrefs_before_call(
            bytes,
            sections,
            section,
            instruction.start_file_offset,
            call_file_offset,
        );
        let argument_setup_scan_floor = function_start_vmaddr
            .and_then(|vmaddr| vmaddr_to_file_offset(section, vmaddr))
            .unwrap_or(instruction.start_file_offset);
        let argument_setups = argument_setups_before_call(
            bytes,
            sections,
            section,
            argument_setup_scan_floor,
            call_file_offset,
        );
        let staged_string_xrefs = staged_string_xrefs_before_call(
            bytes,
            sections,
            section,
            instruction.start_file_offset,
            call_file_offset,
        );
        let table_entry_candidate = table_entry_candidate_before_call(
            bytes,
            sections,
            section,
            instruction.start_file_offset,
            call_file_offset,
            target_vmaddr,
            &staged_string_xrefs,
        );
        calls.push(RelativeCall {
            call_file_offset,
            call_vmaddr,
            target_vmaddr,
            target_function_start_vmaddr,
            target_next_function_start_vmaddr,
            offset_from_xref_instruction_start: call_vmaddr.checked_sub(instruction.start_vmaddr),
            direct_argument_xrefs,
            argument_setups,
            staged_string_xrefs,
            table_entry_candidate,
        });
        if calls.len() >= MAX_NEARBY_CALLS_PER_XREF {
            break;
        }
    }

    calls
}

fn direct_argument_xrefs_before_call(
    bytes: &[u8],
    sections: &[MachOSection],
    code_section: &MachOSection,
    scan_floor_file_offset: usize,
    call_file_offset: usize,
) -> Vec<CallArgumentXref> {
    // Source: Apple documents that ordinary x86_64 Apple-platform calls follow
    // the standard AMD64 psABI. The psABI assigns the first six integer/pointer
    // arguments to rdi, rsi, rdx, rcx, r8, and r9. This pass intentionally only
    // records direct RIP-relative string loads into those registers before a
    // call; staged values (for example lea into rax then move) stay unclassified
    // until a later data-flow slice.
    let scan_start = call_file_offset
        .saturating_sub(CALL_ARGUMENT_SCAN_BYTES)
        .max(scan_floor_file_offset)
        .max(code_section.offset);
    if scan_start >= call_file_offset {
        return Vec::new();
    }

    let mut latest_arguments = BTreeMap::<usize, CallArgumentXref>::new();
    for displacement_file_offset in scan_start..call_file_offset.saturating_sub(3) {
        let Some(displacement) = read_i32_le(bytes, displacement_file_offset) else {
            continue;
        };
        let Some(displacement_vmaddr) =
            file_offset_to_vmaddr_in_section(code_section, displacement_file_offset)
        else {
            continue;
        };
        let Some(instruction) =
            classify_rip_relative_instruction(bytes, code_section, displacement_file_offset)
        else {
            continue;
        };
        let Some(instruction_end) = instruction
            .start_file_offset
            .checked_add(instruction.length)
        else {
            continue;
        };
        if instruction.start_file_offset < scan_start || instruction_end > call_file_offset {
            continue;
        }
        let Some(register) = instruction.reg_operand.as_deref() else {
            continue;
        };
        let Some(argument_index) = sysv_argument_register_index(register) else {
            continue;
        };
        let target = i128::from(displacement_vmaddr) + 4 + i128::from(displacement);
        if target < 0 || target > i128::from(u64::MAX) {
            continue;
        }
        let target_vmaddr = target as u64;
        let Some((target_section, target_file_offset)) =
            vmaddr_to_file_offset_in_sections(sections, target_vmaddr)
        else {
            continue;
        };
        if target_section.contains_instructions() {
            continue;
        }
        let Some(target_preview) =
            read_c_string_preview(bytes, target_file_offset, MAX_HELPER_STRING_PREVIEW_BYTES)
        else {
            continue;
        };
        latest_arguments.insert(
            argument_index,
            CallArgumentXref {
                argument_index,
                register: register.to_owned(),
                source_section: code_section.display_name(),
                displacement_file_offset,
                displacement_vmaddr,
                instruction: Some(instruction),
                target_file_offset,
                target_vmaddr,
                target_section: target_section.display_name(),
                target_preview,
            },
        );
        if latest_arguments.len() >= MAX_CALL_ARGUMENT_XREFS {
            break;
        }
    }
    latest_arguments.into_values().collect()
}

fn argument_setups_before_call(
    bytes: &[u8],
    sections: &[MachOSection],
    code_section: &MachOSection,
    scan_floor_file_offset: usize,
    call_file_offset: usize,
) -> Vec<CallArgumentSetup> {
    // Source basis:
    // - Apple x86_64 code uses the SysV-style integer/pointer argument order
    //   rdi, rsi, rdx, rcx, r8, r9.
    // - Intel SDM Vol. 2A/2B documents RIP-relative ModR/M encodings and
    //   register-to-register `MOV` (`89 /r`, `8B /r`). This recognizer records
    //   only those narrow, source-backed forms observed near Feral helper
    //   calls; unknown data-flow remains unclassified.
    let scan_start = call_file_offset
        .saturating_sub(CALL_ARGUMENT_SCAN_BYTES)
        .max(scan_floor_file_offset)
        .max(code_section.offset);
    if scan_start >= call_file_offset {
        return Vec::new();
    }

    let mut latest_setups = BTreeMap::<usize, CallArgumentSetup>::new();
    for displacement_file_offset in scan_start..call_file_offset.saturating_sub(3) {
        let Some(displacement) = read_i32_le(bytes, displacement_file_offset) else {
            continue;
        };
        let Some(displacement_vmaddr) =
            file_offset_to_vmaddr_in_section(code_section, displacement_file_offset)
        else {
            continue;
        };
        let Some(instruction) =
            classify_rip_relative_instruction(bytes, code_section, displacement_file_offset)
        else {
            continue;
        };
        let Some(instruction_end) = instruction
            .start_file_offset
            .checked_add(instruction.length)
        else {
            continue;
        };
        if instruction.start_file_offset < scan_start || instruction_end > call_file_offset {
            continue;
        }
        if !matches!(
            instruction.kind,
            RipRelativeInstructionKind::Lea | RipRelativeInstructionKind::MovLoad
        ) {
            continue;
        }
        let Some(register) = instruction.reg_operand.as_deref() else {
            continue;
        };
        let register = canonical_gpr64(register);
        let Some(argument_index) = sysv_argument_register_index(register) else {
            continue;
        };
        let target = i128::from(displacement_vmaddr) + 4 + i128::from(displacement);
        if target < 0 || target > i128::from(u64::MAX) {
            continue;
        }
        let target_vmaddr = target as u64;
        let Some((target_section, target_file_offset)) =
            vmaddr_to_file_offset_in_sections(sections, target_vmaddr)
        else {
            continue;
        };
        let target_preview = if target_section.contains_instructions() {
            None
        } else {
            read_c_string_preview(bytes, target_file_offset, MAX_HELPER_STRING_PREVIEW_BYTES)
        };
        latest_setups.insert(
            argument_index,
            CallArgumentSetup {
                argument_index,
                register: register.to_owned(),
                source_kind: CallArgumentSetupKind::RipRelativeAddress,
                source_register: None,
                source_section: code_section.display_name(),
                instruction_file_offset: instruction.start_file_offset,
                instruction_vmaddr: instruction.start_vmaddr,
                opcode_bytes: instruction.opcode_bytes,
                target_file_offset: Some(target_file_offset),
                target_vmaddr: Some(target_vmaddr),
                target_section: Some(target_section.display_name()),
                target_preview,
            },
        );
        if latest_setups.len() >= MAX_CALL_ARGUMENT_SETUPS {
            break;
        }
    }

    for instruction_file_offset in scan_start..call_file_offset {
        let Some((destination_register, source_register, instruction_vmaddr, opcode_bytes, length)) =
            parse_register_to_register_move_at(bytes, code_section, instruction_file_offset)
        else {
            continue;
        };
        let Some(instruction_end) = instruction_file_offset.checked_add(length) else {
            continue;
        };
        if instruction_end > call_file_offset {
            continue;
        }
        let destination_register = canonical_gpr64(&destination_register);
        let source_register = canonical_gpr64(&source_register);
        let Some(argument_index) = sysv_argument_register_index(destination_register) else {
            continue;
        };
        latest_setups.insert(
            argument_index,
            CallArgumentSetup {
                argument_index,
                register: destination_register.to_owned(),
                source_kind: CallArgumentSetupKind::RegisterMove,
                source_register: Some(source_register.to_owned()),
                source_section: code_section.display_name(),
                instruction_file_offset,
                instruction_vmaddr,
                opcode_bytes,
                target_file_offset: None,
                target_vmaddr: None,
                target_section: None,
                target_preview: None,
            },
        );
        if latest_setups.len() >= MAX_CALL_ARGUMENT_SETUPS {
            break;
        }
    }

    latest_setups.into_values().collect()
}

fn staged_string_xrefs_before_call(
    bytes: &[u8],
    sections: &[MachOSection],
    code_section: &MachOSection,
    scan_floor_file_offset: usize,
    call_file_offset: usize,
) -> Vec<StagedCallStringXref> {
    // Source: Intel SDM Vol. 2A defines `LEA r64, m` as loading an effective
    // address, and `MOV r/m64, r64` (`89 /r` with a REX.W prefix) as storing a
    // register into memory. The Feral command table setup around console-style
    // anchors uses this conservative shape: `lea rax, [rip+cstring]` followed
    // immediately by `mov [rip+table_slot], rax`, then a helper call. We record
    // the staged string/table-slot relationship without claiming it is a direct
    // ABI argument or a callable hook.
    let scan_start = call_file_offset
        .saturating_sub(CALL_ARGUMENT_SCAN_BYTES)
        .max(scan_floor_file_offset)
        .max(code_section.offset);
    if scan_start >= call_file_offset {
        return Vec::new();
    }

    let mut latest_loads = BTreeMap::<String, PendingStringLoad>::new();
    let mut staged_xrefs = Vec::new();
    for displacement_file_offset in scan_start..call_file_offset.saturating_sub(3) {
        let Some(displacement) = read_i32_le(bytes, displacement_file_offset) else {
            continue;
        };
        let Some(displacement_vmaddr) =
            file_offset_to_vmaddr_in_section(code_section, displacement_file_offset)
        else {
            continue;
        };
        let Some(instruction) =
            classify_rip_relative_instruction(bytes, code_section, displacement_file_offset)
        else {
            continue;
        };
        let Some(instruction_end) = instruction
            .start_file_offset
            .checked_add(instruction.length)
        else {
            continue;
        };
        if instruction.start_file_offset < scan_start || instruction_end > call_file_offset {
            continue;
        }
        let Some(register) = instruction.reg_operand.as_deref() else {
            continue;
        };
        let register = canonical_gpr64(register).to_owned();
        let target = i128::from(displacement_vmaddr) + 4 + i128::from(displacement);
        if target < 0 || target > i128::from(u64::MAX) {
            continue;
        }
        let target_vmaddr = target as u64;
        let Some((target_section, target_file_offset)) =
            vmaddr_to_file_offset_in_sections(sections, target_vmaddr)
        else {
            continue;
        };
        let target_contains_instructions = target_section.contains_instructions();
        if matches!(
            instruction.kind,
            RipRelativeInstructionKind::Lea | RipRelativeInstructionKind::MovLoad
        ) {
            let target_preview = if instruction.kind == RipRelativeInstructionKind::Lea
                && !target_contains_instructions
            {
                read_c_string_preview(bytes, target_file_offset, MAX_HELPER_STRING_PREVIEW_BYTES)
            } else {
                None
            };
            if let Some(target_preview) = target_preview {
                latest_loads.insert(
                    register.clone(),
                    PendingStringLoad {
                        register,
                        source_section: code_section.display_name(),
                        displacement_file_offset,
                        displacement_vmaddr,
                        instruction,
                        target_file_offset,
                        target_vmaddr,
                        target_section: target_section.display_name(),
                        target_preview,
                    },
                );
            } else {
                latest_loads.remove(&register);
            }
            continue;
        }

        if target_contains_instructions {
            continue;
        }

        if instruction.kind != RipRelativeInstructionKind::MovStore {
            continue;
        }

        let Some(load) = latest_loads.get(&register) else {
            continue;
        };
        let Some(load_end) = load
            .instruction
            .start_file_offset
            .checked_add(load.instruction.length)
        else {
            continue;
        };
        if instruction.start_file_offset.saturating_sub(load_end) > MAX_STAGED_LOAD_TO_STORE_BYTES {
            continue;
        }

        staged_xrefs.push(StagedCallStringXref {
            register: load.register.clone(),
            source_section: load.source_section.clone(),
            load_displacement_file_offset: load.displacement_file_offset,
            load_displacement_vmaddr: load.displacement_vmaddr,
            load_instruction: Some(load.instruction.clone()),
            target_file_offset: load.target_file_offset,
            target_vmaddr: load.target_vmaddr,
            target_section: load.target_section.clone(),
            target_preview: load.target_preview.clone(),
            store_displacement_file_offset: displacement_file_offset,
            store_displacement_vmaddr: displacement_vmaddr,
            store_instruction: Some(instruction),
            store_target_file_offset: target_file_offset,
            store_target_vmaddr: target_vmaddr,
            store_target_section: target_section.display_name(),
        });
        if staged_xrefs.len() >= MAX_STAGED_STRING_XREFS {
            break;
        }
    }

    staged_xrefs
}

fn table_entry_candidate_before_call(
    bytes: &[u8],
    sections: &[MachOSection],
    code_section: &MachOSection,
    scan_floor_file_offset: usize,
    call_file_offset: usize,
    helper_target_vmaddr: u64,
    staged_string_xrefs: &[StagedCallStringXref],
) -> Option<CallTableEntryCandidate> {
    // Source basis:
    // - Intel SDM Vol. 2A: `MOV r/m32, imm32` (`C7 /0 id`) writes an immediate
    //   field into memory, and `MOV r/m64, r64` (`89 /r` with REX.W) writes a
    //   register field into memory.
    // - The installed Feral x86_64 binary shows console command table setup as
    //   staged string stores followed by adjacent numeric/register stores before
    //   a helper call. We only group fields that write within a small same-section
    //   window rooted at the first staged string slot, so this remains read-only
    //   layout evidence rather than a hook/signature claim.
    let entry_base_vmaddr = staged_string_xrefs
        .iter()
        .map(|xref| xref.store_target_vmaddr)
        .min()?;
    let (entry_section, entry_base_file_offset) =
        vmaddr_to_file_offset_in_sections(sections, entry_base_vmaddr)?;
    let entry_section_name = entry_section.display_name();

    let mut string_fields = staged_string_xrefs
        .iter()
        .filter_map(|xref| {
            Some(TableStringField {
                field_offset: xref.store_target_vmaddr.checked_sub(entry_base_vmaddr)?,
                source_file_offset: xref.store_displacement_file_offset,
                source_vmaddr: xref.store_displacement_vmaddr,
                string_file_offset: xref.target_file_offset,
                string_vmaddr: xref.target_vmaddr,
                string_section: xref.target_section.clone(),
                preview: xref.target_preview.clone(),
            })
        })
        .filter(|field| field.field_offset < MAX_TABLE_ENTRY_BYTES)
        .collect::<Vec<_>>();
    string_fields.sort_by_key(|field| field.field_offset);
    if string_fields.is_empty() || string_fields[0].field_offset != 0 {
        return None;
    }

    let staged_store_displacements = staged_string_xrefs
        .iter()
        .map(|xref| xref.store_displacement_file_offset)
        .collect::<BTreeSet<_>>();
    let scan_start = call_file_offset
        .saturating_sub(CALL_ARGUMENT_SCAN_BYTES)
        .max(scan_floor_file_offset)
        .max(code_section.offset);
    if scan_start >= call_file_offset {
        return Some(CallTableEntryCandidate {
            helper_target_vmaddr,
            entry_base_file_offset,
            entry_base_vmaddr,
            entry_section: entry_section_name,
            string_fields,
            immediate_fields: Vec::new(),
            register_fields: Vec::new(),
        });
    }

    let mut immediate_fields = Vec::new();
    let mut register_fields = Vec::new();
    let mut movabs_constants = Vec::<(usize, String, i64)>::new();
    for instruction_offset in scan_start..call_file_offset {
        if let Some((register, value, length)) =
            parse_movabs_register_i64_at(bytes, code_section, instruction_offset)
        {
            if instruction_offset + length <= call_file_offset {
                movabs_constants.push((instruction_offset, register, value));
            }
        }
    }

    for displacement_file_offset in scan_start..call_file_offset.saturating_sub(3) {
        let Some(displacement) = read_i32_le(bytes, displacement_file_offset) else {
            continue;
        };
        let Some(displacement_vmaddr) =
            file_offset_to_vmaddr_in_section(code_section, displacement_file_offset)
        else {
            continue;
        };
        let Some(instruction) =
            classify_rip_relative_instruction(bytes, code_section, displacement_file_offset)
        else {
            continue;
        };
        let Some(instruction_end) = instruction
            .start_file_offset
            .checked_add(instruction.length)
        else {
            continue;
        };
        if instruction.start_file_offset < scan_start || instruction_end > call_file_offset {
            continue;
        }
        let target = i128::from(displacement_vmaddr) + 4 + i128::from(displacement);
        if target < 0 || target > i128::from(u64::MAX) {
            continue;
        }
        let target_vmaddr = target as u64;
        let Some((target_section, _target_file_offset)) =
            vmaddr_to_file_offset_in_sections(sections, target_vmaddr)
        else {
            continue;
        };
        if target_section.display_name() != entry_section_name {
            continue;
        }
        let Some(field_offset) = target_vmaddr.checked_sub(entry_base_vmaddr) else {
            continue;
        };
        if field_offset >= MAX_TABLE_ENTRY_BYTES {
            continue;
        }

        if instruction.kind == RipRelativeInstructionKind::GroupWithImmediate
            && instruction_opcode(&instruction) == Some(0xc7)
        {
            let Some(immediate_offset) = instruction
                .start_file_offset
                .checked_add(instruction.length.saturating_sub(4))
            else {
                continue;
            };
            let Some(value_i32) = read_i32_le(bytes, immediate_offset) else {
                continue;
            };
            immediate_fields.push(TableImmediateField {
                field_offset,
                store_file_offset: instruction.start_file_offset,
                store_vmaddr: instruction.start_vmaddr,
                value_i32,
            });
            if immediate_fields.len() >= MAX_TABLE_ENTRY_IMMEDIATE_FIELDS {
                break;
            }
            continue;
        }

        if instruction.kind == RipRelativeInstructionKind::MovStore
            && !staged_store_displacements.contains(&displacement_file_offset)
        {
            let Some(register) = instruction.reg_operand.as_deref() else {
                continue;
            };
            let register = canonical_gpr64(register);
            let constant_i64 = movabs_constants
                .iter()
                .rev()
                .find(|(offset, constant_register, _)| {
                    *offset < instruction.start_file_offset && constant_register == register
                })
                .map(|(_, _, value)| *value);
            register_fields.push(TableRegisterField {
                field_offset,
                store_file_offset: instruction.start_file_offset,
                store_vmaddr: instruction.start_vmaddr,
                register: register.to_owned(),
                constant_i64,
            });
            if register_fields.len() >= MAX_TABLE_ENTRY_REGISTER_FIELDS {
                break;
            }
        }
    }

    immediate_fields.sort_by_key(|field| field.field_offset);
    register_fields.sort_by_key(|field| field.field_offset);
    Some(CallTableEntryCandidate {
        helper_target_vmaddr,
        entry_base_file_offset,
        entry_base_vmaddr,
        entry_section: entry_section_name,
        string_fields,
        immediate_fields,
        register_fields,
    })
}

fn sysv_argument_register_index(register: &str) -> Option<usize> {
    match register {
        "rdi" | "edi" => Some(1),
        "rsi" | "esi" => Some(2),
        "rdx" | "edx" => Some(3),
        "rcx" | "ecx" => Some(4),
        "r8" | "r8d" => Some(5),
        "r9" | "r9d" => Some(6),
        _ => None,
    }
}

fn instruction_opcode(instruction: &RipRelativeInstruction) -> Option<u8> {
    instruction
        .opcode_bytes
        .iter()
        .copied()
        .find(|byte| !is_legacy_x86_prefix(*byte) && !is_rex_prefix(*byte))
}

fn parse_movabs_register_i64_at(
    bytes: &[u8],
    section: &MachOSection,
    instruction_offset: usize,
) -> Option<(String, i64, usize)> {
    // Intel SDM Vol. 2B documents `MOV r64, imm64` as `REX.W + B8+rd io`.
    // This recognizer is deliberately narrow: it only captures the 64-bit
    // immediate form used immediately before some Feral console table stores.
    if instruction_offset < section.offset {
        return None;
    }
    let section_size = usize::try_from(section.size).ok()?;
    let section_end = section.offset.checked_add(section_size)?;
    if instruction_offset >= section_end {
        return None;
    }

    let rex = *bytes.get(instruction_offset)?;
    if !is_rex_prefix(rex) || rex & 0b1000 == 0 {
        return None;
    }
    let opcode_offset = instruction_offset.checked_add(1)?;
    let opcode = *bytes.get(opcode_offset)?;
    if !(0xb8..=0xbf).contains(&opcode) {
        return None;
    }
    let immediate_offset = opcode_offset.checked_add(1)?;
    let end = immediate_offset.checked_add(8)?;
    if end > section_end {
        return None;
    }
    let immediate = bytes.get(immediate_offset..end)?;
    let rex_b = usize::from(rex & 1);
    let register_index = usize::from(opcode - 0xb8) | (rex_b << 3);
    let value = i64::from_le_bytes(immediate.try_into().ok()?);
    Some((
        gpr_name(register_index, true).to_owned(),
        value,
        end - instruction_offset,
    ))
}

fn parse_register_to_register_move_at(
    bytes: &[u8],
    section: &MachOSection,
    instruction_offset: usize,
) -> Option<(String, String, u64, Vec<u8>, usize)> {
    // Intel SDM Vol. 2B documents `MOV r/m64, r64` as `REX.W + 89 /r`
    // and `MOV r64, r/m64` as `REX.W + 8B /r`. We only accept ModR/M
    // `mod = 11b` register operands, because memory operands require a fuller
    // decoder and are not needed for the observed Feral helper-call setup.
    if instruction_offset < section.offset {
        return None;
    }
    let section_size = usize::try_from(section.size).ok()?;
    let section_end = section.offset.checked_add(section_size)?;
    if instruction_offset >= section_end {
        return None;
    }

    let mut cursor = instruction_offset;
    let mut rex = None::<u8>;
    while cursor < section_end {
        let byte = *bytes.get(cursor)?;
        if is_legacy_x86_prefix(byte) {
            cursor = cursor.checked_add(1)?;
        } else if is_rex_prefix(byte) {
            rex = Some(byte);
            cursor = cursor.checked_add(1)?;
        } else {
            break;
        }
    }

    let opcode = *bytes.get(cursor)?;
    if !matches!(opcode, 0x89 | 0x8b) {
        return None;
    }
    cursor = cursor.checked_add(1)?;
    let modrm = *bytes.get(cursor)?;
    cursor = cursor.checked_add(1)?;
    if cursor > section_end {
        return None;
    }

    let mode = modrm >> 6;
    if mode != 0b11 {
        return None;
    }
    let rex = rex?;
    if rex & 0b1000 == 0 {
        return None;
    }
    let rex_r = usize::from((rex >> 2) & 1);
    let rex_b = usize::from(rex & 1);
    let reg = usize::from((modrm >> 3) & 0b111) | (rex_r << 3);
    let rm = usize::from(modrm & 0b111) | (rex_b << 3);
    let (destination, source) = if opcode == 0x89 {
        (gpr_name(rm, true), gpr_name(reg, true))
    } else {
        (gpr_name(reg, true), gpr_name(rm, true))
    };
    let instruction_vmaddr = section
        .addr
        .checked_add((instruction_offset - section.offset) as u64)?;
    Some((
        destination.to_owned(),
        source.to_owned(),
        instruction_vmaddr,
        bytes.get(instruction_offset..cursor)?.to_vec(),
        cursor - instruction_offset,
    ))
}

fn parse_register_memory_access_at(
    bytes: &[u8],
    section: &MachOSection,
    instruction_offset: usize,
) -> Option<ParsedRegisterMemoryAccess> {
    // Intel SDM Vol. 2A documents ModR/M memory addressing and Vol. 2B
    // documents `MOV r, r/m` (`8A/8B /r`) and `MOV r/m, r` (`89 /r`).
    // This parser intentionally handles only base+disp memory operands; SIB
    // indexed addressing and RIP-relative data are left unclassified for a
    // fuller decoder instead of being guessed.
    if instruction_offset < section.offset {
        return None;
    }
    let section_size = usize::try_from(section.size).ok()?;
    let section_end = section.offset.checked_add(section_size)?;
    if instruction_offset >= section_end {
        return None;
    }

    let mut cursor = instruction_offset;
    let mut rex = None::<u8>;
    while cursor < section_end {
        let byte = *bytes.get(cursor)?;
        if is_legacy_x86_prefix(byte) {
            cursor = cursor.checked_add(1)?;
        } else if is_rex_prefix(byte) {
            rex = Some(byte);
            cursor = cursor.checked_add(1)?;
        } else {
            break;
        }
    }

    let opcode = *bytes.get(cursor)?;
    let (access_kind, width_bits) = match opcode {
        0x8a => (FunctionMemoryAccessKind::Read, 8),
        0x8b => (
            FunctionMemoryAccessKind::Read,
            if rex.map(|value| value & 0b1000 != 0).unwrap_or(false) {
                64
            } else {
                32
            },
        ),
        0x89 => (
            FunctionMemoryAccessKind::Write,
            if rex.map(|value| value & 0b1000 != 0).unwrap_or(false) {
                64
            } else {
                32
            },
        ),
        _ => return None,
    };
    cursor = cursor.checked_add(1)?;
    let modrm = *bytes.get(cursor)?;
    cursor = cursor.checked_add(1)?;
    let mode = modrm >> 6;
    if mode == 0b11 {
        return None;
    }

    let rex_r = usize::from(rex.map(|value| (value >> 2) & 1).unwrap_or(0));
    let rex_b = usize::from(rex.map(|value| value & 1).unwrap_or(0));
    let reg = usize::from((modrm >> 3) & 0b111) | (rex_r << 3);
    let rm_low = modrm & 0b111;
    let mut base_low = rm_low;
    if rm_low == 0b100 {
        let sib = *bytes.get(cursor)?;
        cursor = cursor.checked_add(1)?;
        let index = (sib >> 3) & 0b111;
        if index != 0b100 {
            return None;
        }
        base_low = sib & 0b111;
    }
    if mode == 0 && base_low == 0b101 {
        return None;
    }
    let base = usize::from(base_low) | (rex_b << 3);

    let displacement = match mode {
        0 => 0,
        1 => {
            let value = i8::from_le_bytes([*bytes.get(cursor)?]);
            cursor = cursor.checked_add(1)?;
            i32::from(value)
        }
        2 => {
            let value = read_i32_le(bytes, cursor)?;
            cursor = cursor.checked_add(4)?;
            value
        }
        _ => return None,
    };
    if cursor > section_end {
        return None;
    }
    let instruction_vmaddr = section
        .addr
        .checked_add((instruction_offset - section.offset) as u64)?;
    Some(ParsedRegisterMemoryAccess {
        access_kind,
        base_register: gpr_name(base, true).to_owned(),
        value_register: gpr_name(reg, true).to_owned(),
        displacement,
        width_bits,
        instruction_vmaddr,
        opcode_bytes: bytes.get(instruction_offset..cursor)?.to_vec(),
        length: cursor - instruction_offset,
    })
}

fn canonical_gpr64(register: &str) -> &str {
    match register {
        "eax" | "rax" => "rax",
        "ecx" | "rcx" => "rcx",
        "edx" | "rdx" => "rdx",
        "ebx" | "rbx" => "rbx",
        "esp" | "rsp" => "rsp",
        "ebp" | "rbp" => "rbp",
        "esi" | "rsi" => "rsi",
        "edi" | "rdi" => "rdi",
        "r8d" | "r8" => "r8",
        "r9d" | "r9" => "r9",
        "r10d" | "r10" => "r10",
        "r11d" | "r11" => "r11",
        "r12d" | "r12" => "r12",
        "r13d" | "r13" => "r13",
        "r14d" | "r14" => "r14",
        "r15d" | "r15" => "r15",
        _ => register,
    }
}

fn classify_candidate_helper_functions(
    bytes: &[u8],
    sections: &[MachOSection],
    function_starts: &[u64],
    anchor_groups: [&[HookAnchor]; 3],
) -> Vec<CandidateHelperFunction> {
    let mut groups = BTreeMap::<u64, (usize, BTreeSet<&'static str>)>::new();
    for anchor in anchor_groups.into_iter().flatten() {
        for xref in &anchor.rip_relative_xrefs {
            for call in &xref.nearby_relative_calls {
                let (count, anchors) = groups.entry(call.target_vmaddr).or_default();
                *count += 1;
                anchors.insert(anchor.name);
            }
        }
    }

    groups
        .into_iter()
        .map(|(target_vmaddr, (observed_call_sites, anchor_names))| {
            let (function_start_vmaddr, next_function_start_vmaddr, _) =
                function_context(function_starts, target_vmaddr);
            let body_start_vmaddr = function_start_vmaddr.unwrap_or(target_vmaddr);
            let body = function_body_range(sections, body_start_vmaddr, next_function_start_vmaddr);
            let (
                function_file_offset,
                function_byte_len,
                rip_relative_string_xrefs,
                relative_calls,
                register_moves,
                memory_accesses,
            ) = if let Some((section, start, end)) = body {
                (
                    Some(start),
                    Some(end.saturating_sub(start)),
                    rip_relative_string_xrefs_in_function(bytes, sections, section, start, end),
                    relative_calls_in_function(
                        bytes,
                        sections,
                        section,
                        function_starts,
                        body_start_vmaddr,
                        start,
                        end,
                    ),
                    register_moves_in_function(bytes, section, start, end),
                    memory_accesses_in_function(bytes, section, start, end),
                )
            } else {
                (None, None, Vec::new(), Vec::new(), Vec::new(), Vec::new())
            };

            CandidateHelperFunction {
                target_vmaddr,
                observed_call_sites,
                anchor_names: anchor_names.into_iter().collect(),
                function_start_vmaddr,
                next_function_start_vmaddr,
                function_file_offset,
                function_byte_len,
                rip_relative_string_xrefs,
                relative_calls,
                register_moves,
                memory_accesses,
            }
        })
        .collect()
}

fn function_body_range(
    sections: &[MachOSection],
    function_start_vmaddr: u64,
    next_function_start_vmaddr: Option<u64>,
) -> Option<(&MachOSection, usize, usize)> {
    let section = sections.iter().find(|section| {
        section.contains_instructions()
            && function_start_vmaddr >= section.addr
            && function_start_vmaddr < section.addr.saturating_add(section.size)
    })?;
    let start = vmaddr_to_file_offset(section, function_start_vmaddr)?;
    let section_size = usize::try_from(section.size).ok()?;
    let section_end = section.offset.checked_add(section_size)?;
    let end = next_function_start_vmaddr
        .and_then(|vmaddr| vmaddr_to_file_offset(section, vmaddr))
        .unwrap_or(section_end)
        .min(section_end);
    if start >= end {
        return None;
    }
    Some((section, start, end))
}

fn function_abi_scan_window_at_vmaddr(
    bytes: &[u8],
    sections: &[MachOSection],
    function_starts: &[u64],
    target_vmaddr: u64,
    max_scan_bytes: usize,
) -> Option<FunctionAbiScanWindow> {
    let (function_start_vmaddr, next_function_start_vmaddr, _) =
        function_context(function_starts, target_vmaddr);
    let scan_start_vmaddr = function_start_vmaddr.unwrap_or(target_vmaddr);
    let body = function_body_range(sections, scan_start_vmaddr, next_function_start_vmaddr)
        .or_else(|| direct_function_scan_range(sections, target_vmaddr));
    let (section, start, section_bounded_end) = body?;
    let end = start
        .checked_add(max_scan_bytes)
        .unwrap_or(section_bounded_end)
        .min(section_bounded_end);
    if start >= end || bytes.get(start..end).is_none() {
        return None;
    }
    Some(FunctionAbiScanWindow {
        code_section: section.clone(),
        function_file_offset: start,
        function_scan_len: end - start,
        relative_calls: relative_calls_in_function(
            bytes,
            sections,
            section,
            function_starts,
            scan_start_vmaddr,
            start,
            end,
        ),
        register_moves: register_moves_in_function(bytes, section, start, end),
    })
}

fn direct_function_scan_range(
    sections: &[MachOSection],
    target_vmaddr: u64,
) -> Option<(&MachOSection, usize, usize)> {
    let section = sections.iter().find(|section| {
        section.contains_instructions()
            && target_vmaddr >= section.addr
            && target_vmaddr < section.addr.saturating_add(section.size)
    })?;
    let start = vmaddr_to_file_offset(section, target_vmaddr)?;
    let section_size = usize::try_from(section.size).ok()?;
    let end = section.offset.checked_add(section_size)?;
    if start >= end {
        return None;
    }
    Some((section, start, end))
}

fn rip_relative_string_xrefs_in_function(
    bytes: &[u8],
    sections: &[MachOSection],
    code_section: &MachOSection,
    start_file_offset: usize,
    end_file_offset: usize,
) -> Vec<FunctionStringXref> {
    let mut xrefs = Vec::new();
    for displacement_file_offset in start_file_offset..end_file_offset.saturating_sub(3) {
        let Some(displacement) = read_i32_le(bytes, displacement_file_offset) else {
            continue;
        };
        let Some(displacement_vmaddr) =
            file_offset_to_vmaddr_in_section(code_section, displacement_file_offset)
        else {
            continue;
        };
        let target = i128::from(displacement_vmaddr) + 4 + i128::from(displacement);
        if target < 0 || target > i128::from(u64::MAX) {
            continue;
        }
        let target_vmaddr = target as u64;
        let Some(instruction) =
            classify_rip_relative_instruction(bytes, code_section, displacement_file_offset)
        else {
            continue;
        };
        let Some(instruction_end) = instruction
            .start_file_offset
            .checked_add(instruction.length)
        else {
            continue;
        };
        if instruction.start_file_offset < start_file_offset || instruction_end > end_file_offset {
            continue;
        }
        let Some((target_section, target_file_offset)) =
            vmaddr_to_file_offset_in_sections(sections, target_vmaddr)
        else {
            continue;
        };
        if target_section.contains_instructions() {
            continue;
        }
        let Some(target_preview) =
            read_c_string_preview(bytes, target_file_offset, MAX_HELPER_STRING_PREVIEW_BYTES)
        else {
            continue;
        };
        xrefs.push(FunctionStringXref {
            source_section: code_section.display_name(),
            displacement_file_offset,
            displacement_vmaddr,
            instruction: Some(instruction),
            target_file_offset,
            target_vmaddr,
            target_section: target_section.display_name(),
            target_preview,
        });
        if xrefs.len() >= MAX_HELPER_STRING_XREFS {
            break;
        }
    }
    xrefs
}

fn relative_calls_in_function(
    bytes: &[u8],
    sections: &[MachOSection],
    section: &MachOSection,
    function_starts: &[u64],
    function_start_vmaddr: u64,
    start_file_offset: usize,
    end_file_offset: usize,
) -> Vec<FunctionRelativeCall> {
    let mut calls = Vec::new();
    for call_file_offset in start_file_offset..end_file_offset.saturating_sub(4) {
        if bytes.get(call_file_offset) != Some(&0xe8) {
            continue;
        }
        let Some(displacement) = read_i32_le(bytes, call_file_offset + 1) else {
            continue;
        };
        let Some(call_vmaddr) = file_offset_to_vmaddr_in_section(section, call_file_offset) else {
            continue;
        };
        let target = i128::from(call_vmaddr) + 5 + i128::from(displacement);
        if target < 0 || target > i128::from(u64::MAX) {
            continue;
        }
        let target_vmaddr = target as u64;
        let Some((target_section, _)) = vmaddr_to_file_offset_in_sections(sections, target_vmaddr)
        else {
            continue;
        };
        if !target_section.contains_instructions() {
            continue;
        }
        let (target_function_start_vmaddr, target_next_function_start_vmaddr, _) =
            function_context(function_starts, target_vmaddr);
        calls.push(FunctionRelativeCall {
            call_file_offset,
            call_vmaddr,
            target_vmaddr,
            target_function_start_vmaddr,
            target_next_function_start_vmaddr,
            offset_from_function_start: call_vmaddr.checked_sub(function_start_vmaddr),
        });
        if calls.len() >= MAX_HELPER_RELATIVE_CALLS {
            break;
        }
    }
    calls
}

fn register_moves_in_function(
    bytes: &[u8],
    section: &MachOSection,
    start_file_offset: usize,
    end_file_offset: usize,
) -> Vec<FunctionRegisterMove> {
    let mut moves = Vec::new();
    let mut instruction_file_offset = start_file_offset;
    while instruction_file_offset < end_file_offset {
        let Some((destination_register, source_register, instruction_vmaddr, opcode_bytes, length)) =
            parse_register_to_register_move_at(bytes, section, instruction_file_offset)
        else {
            instruction_file_offset += 1;
            continue;
        };
        let Some(instruction_end) = instruction_file_offset.checked_add(length) else {
            instruction_file_offset += 1;
            continue;
        };
        if instruction_end > end_file_offset {
            instruction_file_offset += 1;
            continue;
        }
        moves.push(FunctionRegisterMove {
            destination_register: canonical_gpr64(&destination_register).to_owned(),
            source_register: canonical_gpr64(&source_register).to_owned(),
            instruction_file_offset,
            instruction_vmaddr,
            opcode_bytes,
        });
        if moves.len() >= MAX_HELPER_REGISTER_MOVES {
            break;
        }
        instruction_file_offset = instruction_end;
    }
    moves
}

fn memory_accesses_in_function(
    bytes: &[u8],
    section: &MachOSection,
    start_file_offset: usize,
    end_file_offset: usize,
) -> Vec<FunctionMemoryAccess> {
    let mut accesses = Vec::new();
    let mut aliases = BTreeMap::<String, usize>::new();

    let mut instruction_file_offset = start_file_offset;
    while instruction_file_offset < end_file_offset {
        if let Some((destination_register, source_register, _, _, length)) =
            parse_register_to_register_move_at(bytes, section, instruction_file_offset)
        {
            if let Some(instruction_end) = instruction_file_offset.checked_add(length) {
                if instruction_end > end_file_offset {
                    instruction_file_offset += 1;
                    continue;
                }
                let destination_register = canonical_gpr64(&destination_register).to_owned();
                let source_register = canonical_gpr64(&source_register);
                if let Some(argument_index) = sysv_argument_register_index(source_register) {
                    aliases.insert(destination_register, argument_index);
                } else if let Some(argument_index) = aliases.get(source_register).copied() {
                    aliases.insert(destination_register, argument_index);
                } else {
                    aliases.remove(&destination_register);
                }
                instruction_file_offset = instruction_end;
                continue;
            }
        }

        let Some(parsed_access) =
            parse_register_memory_access_at(bytes, section, instruction_file_offset)
        else {
            instruction_file_offset += 1;
            continue;
        };
        let Some(instruction_end) = instruction_file_offset.checked_add(parsed_access.length)
        else {
            instruction_file_offset += 1;
            continue;
        };
        if instruction_end > end_file_offset {
            instruction_file_offset += 1;
            continue;
        }
        let base_register = canonical_gpr64(&parsed_access.base_register).to_owned();
        let argument_index = sysv_argument_register_index(&base_register)
            .or_else(|| aliases.get(&base_register).copied());
        let Some(argument_index) = argument_index else {
            instruction_file_offset = instruction_end;
            continue;
        };
        accesses.push(FunctionMemoryAccess {
            access_kind: parsed_access.access_kind,
            argument_index: Some(argument_index),
            base_register,
            value_register: canonical_gpr64(&parsed_access.value_register).to_owned(),
            displacement: parsed_access.displacement,
            width_bits: parsed_access.width_bits,
            instruction_file_offset,
            instruction_vmaddr: parsed_access.instruction_vmaddr,
            opcode_bytes: parsed_access.opcode_bytes,
        });
        if accesses.len() >= MAX_HELPER_MEMORY_ACCESSES {
            break;
        }
        instruction_file_offset = instruction_end;
    }

    accesses
}

fn raw_memory_accesses_in_function(
    bytes: &[u8],
    section: &MachOSection,
    start_file_offset: usize,
    end_file_offset: usize,
) -> Vec<ParsedRegisterMemoryAccess> {
    let mut accesses = Vec::new();
    let mut instruction_file_offset = start_file_offset;
    while instruction_file_offset < end_file_offset {
        let Some(access) = parse_register_memory_access_at(bytes, section, instruction_file_offset)
        else {
            instruction_file_offset += 1;
            continue;
        };
        let Some(instruction_end) = instruction_file_offset.checked_add(access.length) else {
            instruction_file_offset += 1;
            continue;
        };
        if instruction_end > end_file_offset {
            instruction_file_offset += 1;
            continue;
        }
        accesses.push(ParsedRegisterMemoryAccess {
            access_kind: access.access_kind,
            base_register: canonical_gpr64(&access.base_register).to_owned(),
            value_register: canonical_gpr64(&access.value_register).to_owned(),
            displacement: access.displacement,
            width_bits: access.width_bits,
            instruction_vmaddr: access.instruction_vmaddr,
            opcode_bytes: access.opcode_bytes,
            length: access.length,
        });
        instruction_file_offset = instruction_end;
    }

    accesses
}

fn rip_relative_data_accesses_in_function(
    bytes: &[u8],
    segments: &[MachOSegment],
    code_section: &MachOSection,
    start_file_offset: usize,
    end_file_offset: usize,
) -> Vec<RipRelativeDataAccess> {
    let mut accesses = Vec::new();
    for displacement_file_offset in start_file_offset..end_file_offset.saturating_sub(3) {
        let Some(displacement) = read_i32_le(bytes, displacement_file_offset) else {
            continue;
        };
        let Some(displacement_vmaddr) =
            file_offset_to_vmaddr_in_section(code_section, displacement_file_offset)
        else {
            continue;
        };
        let target = i128::from(displacement_vmaddr) + 4 + i128::from(displacement);
        if target < 0 || target > i128::from(u64::MAX) {
            continue;
        }
        let Some(instruction) =
            classify_rip_relative_instruction(bytes, code_section, displacement_file_offset)
        else {
            continue;
        };
        let access_kind = match instruction.kind {
            RipRelativeInstructionKind::MovLoad => FunctionMemoryAccessKind::Read,
            RipRelativeInstructionKind::MovStore => FunctionMemoryAccessKind::Write,
            _ => continue,
        };
        let Some(instruction_end) = instruction
            .start_file_offset
            .checked_add(instruction.length)
        else {
            continue;
        };
        if instruction.start_file_offset < start_file_offset || instruction_end > end_file_offset {
            continue;
        }
        let target_vmaddr = target as u64;
        accesses.push(RipRelativeDataAccess {
            access_kind,
            target_vmaddr,
            target_segment_name: vmaddr_to_segment(segments, target_vmaddr)
                .map(|segment| segment.segname.clone()),
            instruction_file_offset: instruction.start_file_offset,
            instruction_vmaddr: instruction.start_vmaddr,
        });
    }
    accesses
}

fn vmaddr_to_file_offset(section: &MachOSection, vmaddr: u64) -> Option<usize> {
    let section_end = section.addr.checked_add(section.size)?;
    if vmaddr < section.addr || vmaddr >= section_end {
        return None;
    }
    let offset = vmaddr.checked_sub(section.addr)?;
    section.offset.checked_add(usize::try_from(offset).ok()?)
}

fn file_offset_to_vmaddr_in_section(section: &MachOSection, file_offset: usize) -> Option<u64> {
    if file_offset < section.offset {
        return None;
    }
    let section_size = usize::try_from(section.size).ok()?;
    let section_end = section.offset.checked_add(section_size)?;
    if file_offset >= section_end {
        return None;
    }
    section
        .addr
        .checked_add((file_offset - section.offset) as u64)
}

fn vmaddr_to_file_offset_in_sections(
    sections: &[MachOSection],
    vmaddr: u64,
) -> Option<(&MachOSection, usize)> {
    sections
        .iter()
        .find_map(|section| vmaddr_to_file_offset(section, vmaddr).map(|offset| (section, offset)))
}

fn file_offset_to_vmaddr(segments: &[MachOSegment], file_offset: usize) -> Option<u64> {
    let file_offset = file_offset as u64;
    segments.iter().find_map(|segment| {
        let file_end = segment.fileoff.checked_add(segment.filesize)?;
        if segment.filesize != 0 && file_offset >= segment.fileoff && file_offset < file_end {
            Some(segment.vmaddr + (file_offset - segment.fileoff))
        } else {
            None
        }
    })
}

fn vmaddr_to_segment(segments: &[MachOSegment], vmaddr: u64) -> Option<&MachOSegment> {
    segments.iter().find(|segment| {
        let Some(vm_end) = segment.vmaddr.checked_add(segment.vmsize) else {
            return false;
        };
        segment.vmsize != 0 && vmaddr >= segment.vmaddr && vmaddr < vm_end
    })
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn read_c_string_preview(bytes: &[u8], offset: usize, max_len: usize) -> Option<String> {
    let mut raw = Vec::new();
    for byte in bytes.get(offset..)?.iter().copied().take(max_len) {
        match byte {
            0 => break,
            b'\n' => raw.extend_from_slice(b"\\n"),
            b'\r' => raw.extend_from_slice(b"\\r"),
            b'\t' => raw.extend_from_slice(b"\\t"),
            0x20..=0x7e => raw.push(byte),
            _ => return None,
        }
    }
    if raw.len() < 3 {
        return None;
    }
    String::from_utf8(raw).ok()
}

fn fixed_cstr(bytes: &[u8], offset: usize, len: usize) -> String {
    bytes
        .get(offset..offset + len)
        .map(|value| {
            let end = value
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(value.len());
            String::from_utf8_lossy(&value[..end]).into_owned()
        })
        .unwrap_or_default()
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    let value = bytes.get(offset..offset + 4)?;
    Some(u32::from_le_bytes(value.try_into().ok()?))
}

#[cfg(test)]
fn read_u16_le(bytes: &[u8], offset: usize) -> Option<u16> {
    let value = bytes.get(offset..offset + 2)?;
    Some(u16::from_le_bytes(value.try_into().ok()?))
}

fn read_u64_le(bytes: &[u8], offset: usize) -> Option<u64> {
    let value = bytes.get(offset..offset + 8)?;
    Some(u64::from_le_bytes(value.try_into().ok()?))
}

fn read_i32_le(bytes: &[u8], offset: usize) -> Option<i32> {
    let value = bytes.get(offset..offset + 4)?;
    Some(i32::from_le_bytes(value.try_into().ok()?))
}

fn read_uleb128(bytes: &[u8], offset: usize) -> Option<(u64, usize)> {
    let mut value = 0u64;
    let mut shift = 0u32;
    let mut index = offset;

    loop {
        let byte = *bytes.get(index)?;
        index += 1;
        value |= u64::from(byte & 0x7f).checked_shl(shift)?;
        if byte & 0x80 == 0 {
            return Some((value, index));
        }
        shift = shift.checked_add(7)?;
        if shift >= 64 {
            return None;
        }
    }
}

fn write_load_marker_from_args(
    path: PathBuf,
    args: impl IntoIterator<Item = String>,
) -> std::io::Result<()> {
    let args = args.into_iter().collect::<Vec<_>>();
    let mod_arg =
        feral_mod_arg_from_args(args.iter().cloned()).unwrap_or_else(|| "<unknown>".into());
    let summary = contract_summary();
    append_log_line(
        &path,
        &format!(
            "loaded name={} abi={} target={} mod={} contracts={} implemented={} native_hooks={}",
            runtime_name(),
            runtime_abi_version(),
            runtime_target_triple(),
            mod_arg,
            summary.total,
            summary.implemented_count(),
            summary.native_hook_required
        ),
    )?;
    MacOsRuntime::from_feral_args(args, path).write_ready_marker()
}

fn append_log_line(path: &Path, line: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(file, "{line}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CStr;
    use std::sync::Mutex;

    static TEST_COMMAND_ORIGINAL_CALLS: AtomicUsize = AtomicUsize::new(0);
    static TEST_COMMAND_CONTEXT: AtomicUsize = AtomicUsize::new(0);
    static TEST_COMMAND_HANDLER: AtomicUsize = AtomicUsize::new(0);
    static TEST_COMMAND_NAME_LEN: AtomicUsize = AtomicUsize::new(0);
    static TEST_CONSOLE_ORIGINAL_CALLS: AtomicUsize = AtomicUsize::new(0);
    static TEST_CONSOLE_CONTEXT: AtomicUsize = AtomicUsize::new(0);
    static TEST_CONSOLE_TABLE: AtomicUsize = AtomicUsize::new(0);
    static TEST_CONSOLE_VARIANT: AtomicUsize = AtomicUsize::new(0);
    static TEST_SCRIPT_ALLOCATOR_SIZE: AtomicUsize = AtomicUsize::new(0);
    static TEST_SCRIPT_ALLOCATOR_RETURN: AtomicUsize = AtomicUsize::new(0);
    static TEST_SCRIPT_FACTORY_PARSER: AtomicUsize = AtomicUsize::new(0);
    static TEST_SCRIPT_FACTORY_RETURN: AtomicUsize = AtomicUsize::new(0);
    static TEST_SCRIPT_METHOD_OBJECT: AtomicUsize = AtomicUsize::new(0);
    static CALL_THROUGH_STATE_TEST_LOCK: Mutex<()> = Mutex::new(());

    unsafe extern "C" fn test_command_registration_original(
        registration_context: *mut c_void,
        command_name: *const c_char,
        handler_function: *const c_void,
    ) {
        TEST_COMMAND_ORIGINAL_CALLS.fetch_add(1, Ordering::Relaxed);
        TEST_COMMAND_CONTEXT.store(registration_context as usize, Ordering::Relaxed);
        TEST_COMMAND_HANDLER.store(handler_function as usize, Ordering::Relaxed);
        let command_name_len = if command_name.is_null() {
            0
        } else {
            unsafe { CStr::from_ptr(command_name) }.to_bytes().len()
        };
        TEST_COMMAND_NAME_LEN.store(command_name_len, Ordering::Relaxed);
    }

    unsafe extern "C" fn test_console_table_original(
        console_context: *mut c_void,
        table_base: *mut c_void,
        variant_payload: *mut c_void,
    ) {
        TEST_CONSOLE_ORIGINAL_CALLS.fetch_add(1, Ordering::Relaxed);
        TEST_CONSOLE_CONTEXT.store(console_context as usize, Ordering::Relaxed);
        TEST_CONSOLE_TABLE.store(table_base as usize, Ordering::Relaxed);
        TEST_CONSOLE_VARIANT.store(variant_payload as usize, Ordering::Relaxed);
    }

    unsafe extern "C" fn test_script_command_allocator(size: usize) -> *mut c_void {
        TEST_SCRIPT_ALLOCATOR_SIZE.store(size, Ordering::Relaxed);
        TEST_SCRIPT_ALLOCATOR_RETURN.load(Ordering::Relaxed) as *mut c_void
    }

    unsafe extern "C" fn test_script_command_object_factory(
        parser_input: *mut c_void,
    ) -> *mut c_void {
        TEST_SCRIPT_FACTORY_PARSER.store(parser_input as usize, Ordering::Relaxed);
        TEST_SCRIPT_FACTORY_RETURN.load(Ordering::Relaxed) as *mut c_void
    }

    unsafe extern "C" fn test_script_command_object_method(object: *mut c_void) {
        TEST_SCRIPT_METHOD_OBJECT.store(object as usize, Ordering::Relaxed);
    }

    fn read_log(path: &std::path::Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    fn synthetic_macho_with_segment(cputype: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        let filesize = (MACH_HEADER_64_SIZE + SEGMENT_COMMAND_64_SIZE + payload.len()) as u64;

        bytes.extend_from_slice(MH_MAGIC_64_LE);
        bytes.extend_from_slice(cputype);
        bytes.extend_from_slice(&0u32.to_le_bytes()); // cpusubtype
        bytes.extend_from_slice(&2u32.to_le_bytes()); // MH_EXECUTE
        bytes.extend_from_slice(&1u32.to_le_bytes()); // ncmds
        bytes.extend_from_slice(&(SEGMENT_COMMAND_64_SIZE as u32).to_le_bytes()); // sizeofcmds
        bytes.extend_from_slice(&0u32.to_le_bytes()); // flags
        bytes.extend_from_slice(&0u32.to_le_bytes()); // reserved

        bytes.extend_from_slice(&LC_SEGMENT_64.to_le_bytes());
        bytes.extend_from_slice(&(SEGMENT_COMMAND_64_SIZE as u32).to_le_bytes());
        bytes.extend_from_slice(&[0u8; 16]); // segname
        bytes.extend_from_slice(&0x1_0000_0000u64.to_le_bytes()); // vmaddr
        bytes.extend_from_slice(&filesize.to_le_bytes()); // vmsize
        bytes.extend_from_slice(&0u64.to_le_bytes()); // fileoff
        bytes.extend_from_slice(&filesize.to_le_bytes()); // filesize
        bytes.extend_from_slice(&0i32.to_le_bytes()); // maxprot
        bytes.extend_from_slice(&0i32.to_le_bytes()); // initprot
        bytes.extend_from_slice(&0u32.to_le_bytes()); // nsects
        bytes.extend_from_slice(&0u32.to_le_bytes()); // flags

        bytes.extend_from_slice(payload);
        bytes
    }

    fn synthetic_macho_with_text_xref_to_cstring(anchor: &str) -> Vec<u8> {
        let segment_command_size = SEGMENT_COMMAND_64_SIZE + (2 * SECTION_64_SIZE);
        let command_size = segment_command_size + LINKEDIT_DATA_COMMAND_SIZE;
        let text_offset = 0x200usize;
        let cstring_offset = 0x300usize;
        let function_starts_offset = 0x380usize;
        let base_vmaddr = 0x1_0000_0000u64;
        let text_vmaddr = base_vmaddr + text_offset as u64;
        let helper_vmaddr = base_vmaddr + 0x260;
        let cstring_vmaddr = base_vmaddr + cstring_offset as u64;
        let mut cstring = anchor.as_bytes().to_vec();
        cstring.push(0);
        let mut function_starts = Vec::new();
        push_uleb128(&mut function_starts, text_offset as u64);
        push_uleb128(&mut function_starts, 0x60);
        push_uleb128(&mut function_starts, 0);

        let displacement = i32::try_from(cstring_vmaddr as i128 - (text_vmaddr as i128 + 7))
            .expect("synthetic fixture displacement fits i32");
        let call_vmaddr = text_vmaddr + 9;
        let call_displacement = i32::try_from(helper_vmaddr as i128 - (call_vmaddr as i128 + 5))
            .expect("synthetic call displacement fits i32");
        let mut text = vec![0x48, 0x8d, 0x3d];
        text.extend_from_slice(&displacement.to_le_bytes());
        text.extend_from_slice(&[0x90, 0x90, 0xe8]);
        text.extend_from_slice(&call_displacement.to_le_bytes());
        text.resize(0x60, 0x90);
        text.push(0xc3);

        let filesize = cstring_offset + cstring.len();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(MH_MAGIC_64_LE);
        bytes.extend_from_slice(CPU_TYPE_X86_64_LE);
        bytes.extend_from_slice(&0u32.to_le_bytes()); // cpusubtype
        bytes.extend_from_slice(&2u32.to_le_bytes()); // MH_EXECUTE
        bytes.extend_from_slice(&2u32.to_le_bytes()); // ncmds
        bytes.extend_from_slice(&(command_size as u32).to_le_bytes()); // sizeofcmds
        bytes.extend_from_slice(&0u32.to_le_bytes()); // flags
        bytes.extend_from_slice(&0u32.to_le_bytes()); // reserved

        bytes.extend_from_slice(&LC_SEGMENT_64.to_le_bytes());
        bytes.extend_from_slice(&(segment_command_size as u32).to_le_bytes());
        push_fixed_cstr(&mut bytes, "__TEXT", 16);
        bytes.extend_from_slice(&base_vmaddr.to_le_bytes());
        bytes.extend_from_slice(&(filesize as u64).to_le_bytes()); // vmsize
        bytes.extend_from_slice(&0u64.to_le_bytes()); // fileoff
        bytes.extend_from_slice(&(filesize as u64).to_le_bytes()); // filesize
        bytes.extend_from_slice(&0i32.to_le_bytes()); // maxprot
        bytes.extend_from_slice(&0i32.to_le_bytes()); // initprot
        bytes.extend_from_slice(&2u32.to_le_bytes()); // nsects
        bytes.extend_from_slice(&0u32.to_le_bytes()); // flags

        push_section_64(
            &mut bytes,
            "__text",
            "__TEXT",
            text_vmaddr,
            text.len() as u64,
            text_offset,
            S_ATTR_PURE_INSTRUCTIONS,
        );
        push_section_64(
            &mut bytes,
            "__cstring",
            "__TEXT",
            cstring_vmaddr,
            cstring.len() as u64,
            cstring_offset,
            0,
        );

        bytes.extend_from_slice(&LC_FUNCTION_STARTS.to_le_bytes());
        bytes.extend_from_slice(&(LINKEDIT_DATA_COMMAND_SIZE as u32).to_le_bytes());
        bytes.extend_from_slice(&(function_starts_offset as u32).to_le_bytes());
        bytes.extend_from_slice(&(function_starts.len() as u32).to_le_bytes());

        bytes.resize(text_offset, 0);
        bytes.extend_from_slice(&text);
        bytes.resize(cstring_offset, 0);
        bytes.extend_from_slice(&cstring);
        bytes.resize(function_starts_offset, 0);
        bytes.extend_from_slice(&function_starts);
        bytes
    }

    fn synthetic_macho_with_helper_body(anchor: &str, helper_marker: &str) -> Vec<u8> {
        let segment_command_size = SEGMENT_COMMAND_64_SIZE + (2 * SECTION_64_SIZE);
        let command_size = segment_command_size + LINKEDIT_DATA_COMMAND_SIZE;
        let text_offset = 0x200usize;
        let helper_offset = 0x260usize;
        let nested_offset = 0x2a0usize;
        let cstring_offset = 0x400usize;
        let function_starts_offset = 0x4a0usize;
        let base_vmaddr = 0x1_0000_0000u64;
        let text_vmaddr = base_vmaddr + text_offset as u64;
        let helper_vmaddr = base_vmaddr + helper_offset as u64;
        let nested_vmaddr = base_vmaddr + nested_offset as u64;
        let cstring_vmaddr = base_vmaddr + cstring_offset as u64;
        let helper_marker_offset = cstring_offset + anchor.len() + 1;
        let helper_marker_vmaddr = base_vmaddr + helper_marker_offset as u64;

        let mut cstring = anchor.as_bytes().to_vec();
        cstring.push(0);
        cstring.extend_from_slice(helper_marker.as_bytes());
        cstring.push(0);

        let mut function_starts = Vec::new();
        push_uleb128(&mut function_starts, text_offset as u64);
        push_uleb128(&mut function_starts, (helper_offset - text_offset) as u64);
        push_uleb128(&mut function_starts, (nested_offset - helper_offset) as u64);
        push_uleb128(&mut function_starts, 0);

        let root_anchor_displacement =
            i32::try_from(cstring_vmaddr as i128 - (text_vmaddr as i128 + 7))
                .expect("synthetic fixture displacement fits i32");
        let root_call_vmaddr = text_vmaddr + 9;
        let root_call_displacement =
            i32::try_from(helper_vmaddr as i128 - (root_call_vmaddr as i128 + 5))
                .expect("synthetic call displacement fits i32");
        let helper_marker_displacement =
            i32::try_from(helper_marker_vmaddr as i128 - (helper_vmaddr as i128 + 7))
                .expect("synthetic helper displacement fits i32");
        let helper_call_vmaddr = helper_vmaddr + 8;
        let helper_call_displacement =
            i32::try_from(nested_vmaddr as i128 - (helper_call_vmaddr as i128 + 5))
                .expect("synthetic helper call displacement fits i32");

        let mut text = vec![0x48, 0x8d, 0x35];
        text.extend_from_slice(&root_anchor_displacement.to_le_bytes());
        text.extend_from_slice(&[0x90, 0x90, 0xe8]);
        text.extend_from_slice(&root_call_displacement.to_le_bytes());
        text.resize(helper_offset - text_offset, 0x90);
        text.extend_from_slice(&[0x48, 0x8d, 0x35]);
        text.extend_from_slice(&helper_marker_displacement.to_le_bytes());
        text.push(0x90);
        text.push(0xe8);
        text.extend_from_slice(&helper_call_displacement.to_le_bytes());
        // Observed helper-body shapes from the installed Feral binary:
        // `mov rbx,rdi`, `mov edx,[rdi+0xc]`, `mov r12,[rsi+8]`.
        text.extend_from_slice(&[0x48, 0x89, 0xfb, 0x8b, 0x57, 0x0c]);
        text.extend_from_slice(&[0x4c, 0x8b, 0x66, 0x08]);
        text.resize(nested_offset - text_offset, 0x90);
        text.push(0xc3);

        let filesize = function_starts_offset + function_starts.len();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(MH_MAGIC_64_LE);
        bytes.extend_from_slice(CPU_TYPE_X86_64_LE);
        bytes.extend_from_slice(&0u32.to_le_bytes()); // cpusubtype
        bytes.extend_from_slice(&2u32.to_le_bytes()); // MH_EXECUTE
        bytes.extend_from_slice(&2u32.to_le_bytes()); // ncmds
        bytes.extend_from_slice(&(command_size as u32).to_le_bytes()); // sizeofcmds
        bytes.extend_from_slice(&0u32.to_le_bytes()); // flags
        bytes.extend_from_slice(&0u32.to_le_bytes()); // reserved

        bytes.extend_from_slice(&LC_SEGMENT_64.to_le_bytes());
        bytes.extend_from_slice(&(segment_command_size as u32).to_le_bytes());
        push_fixed_cstr(&mut bytes, "__TEXT", 16);
        bytes.extend_from_slice(&base_vmaddr.to_le_bytes());
        bytes.extend_from_slice(&(filesize as u64).to_le_bytes()); // vmsize
        bytes.extend_from_slice(&0u64.to_le_bytes()); // fileoff
        bytes.extend_from_slice(&(filesize as u64).to_le_bytes()); // filesize
        bytes.extend_from_slice(&0i32.to_le_bytes()); // maxprot
        bytes.extend_from_slice(&0i32.to_le_bytes()); // initprot
        bytes.extend_from_slice(&2u32.to_le_bytes()); // nsects
        bytes.extend_from_slice(&0u32.to_le_bytes()); // flags

        push_section_64(
            &mut bytes,
            "__text",
            "__TEXT",
            text_vmaddr,
            text.len() as u64,
            text_offset,
            S_ATTR_PURE_INSTRUCTIONS,
        );
        push_section_64(
            &mut bytes,
            "__cstring",
            "__TEXT",
            cstring_vmaddr,
            cstring.len() as u64,
            cstring_offset,
            0,
        );

        bytes.extend_from_slice(&LC_FUNCTION_STARTS.to_le_bytes());
        bytes.extend_from_slice(&(LINKEDIT_DATA_COMMAND_SIZE as u32).to_le_bytes());
        bytes.extend_from_slice(&(function_starts_offset as u32).to_le_bytes());
        bytes.extend_from_slice(&(function_starts.len() as u32).to_le_bytes());

        bytes.resize(text_offset, 0);
        bytes.extend_from_slice(&text);
        bytes.resize(cstring_offset, 0);
        bytes.extend_from_slice(&cstring);
        bytes.resize(function_starts_offset, 0);
        bytes.extend_from_slice(&function_starts);
        bytes
    }

    fn synthetic_macho_with_staged_rax_store_before_call(anchor: &str) -> Vec<u8> {
        let segment_command_size = SEGMENT_COMMAND_64_SIZE + (3 * SECTION_64_SIZE);
        let command_size = segment_command_size + LINKEDIT_DATA_COMMAND_SIZE;
        let text_offset = 0x200usize;
        let helper_offset = 0x260usize;
        let data_offset = 0x300usize;
        let cstring_offset = 0x380usize;
        let function_starts_offset = 0x420usize;
        let base_vmaddr = 0x1_0000_0000u64;
        let text_vmaddr = base_vmaddr + text_offset as u64;
        let helper_vmaddr = base_vmaddr + helper_offset as u64;
        let data_vmaddr = base_vmaddr + data_offset as u64;
        let cstring_vmaddr = base_vmaddr + cstring_offset as u64;
        let mut cstring = anchor.as_bytes().to_vec();
        cstring.push(0);
        let invalid_preview_vmaddr = cstring_vmaddr + cstring.len() as u64;
        cstring.extend_from_slice(b"bad\x01preview\0");
        let mut data = vec![0u8; 0x20];

        let mut function_starts = Vec::new();
        push_uleb128(&mut function_starts, text_offset as u64);
        push_uleb128(&mut function_starts, (helper_offset - text_offset) as u64);
        push_uleb128(&mut function_starts, 0);

        let load_displacement = i32::try_from(cstring_vmaddr as i128 - (text_vmaddr as i128 + 7))
            .expect("synthetic load displacement fits i32");
        let store_displacement =
            i32::try_from(data_vmaddr as i128 - ((text_vmaddr + 7) as i128 + 7))
                .expect("synthetic store displacement fits i32");
        let invalid_load_displacement =
            i32::try_from(invalid_preview_vmaddr as i128 - ((text_vmaddr + 14) as i128 + 7))
                .expect("synthetic invalid load displacement fits i32");
        let second_store_displacement =
            i32::try_from((data_vmaddr + 8) as i128 - ((text_vmaddr + 21) as i128 + 7))
                .expect("synthetic second store displacement fits i32");
        let call_vmaddr = text_vmaddr + 0x1f;
        let call_displacement = i32::try_from(helper_vmaddr as i128 - (call_vmaddr as i128 + 5))
            .expect("synthetic call displacement fits i32");

        let mut text = vec![0x48, 0x8d, 0x05];
        text.extend_from_slice(&load_displacement.to_le_bytes());
        text.extend_from_slice(&[0x48, 0x89, 0x05]);
        text.extend_from_slice(&store_displacement.to_le_bytes());
        text.extend_from_slice(&[0x48, 0x8d, 0x05]);
        text.extend_from_slice(&invalid_load_displacement.to_le_bytes());
        text.extend_from_slice(&[0x48, 0x89, 0x05]);
        text.extend_from_slice(&second_store_displacement.to_le_bytes());
        text.extend_from_slice(&[0x48, 0x89, 0xdf, 0xe8]);
        text.extend_from_slice(&call_displacement.to_le_bytes());
        text.resize(helper_offset - text_offset, 0x90);
        text.push(0xc3);

        let filesize = function_starts_offset + function_starts.len();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(MH_MAGIC_64_LE);
        bytes.extend_from_slice(CPU_TYPE_X86_64_LE);
        bytes.extend_from_slice(&0u32.to_le_bytes()); // cpusubtype
        bytes.extend_from_slice(&2u32.to_le_bytes()); // MH_EXECUTE
        bytes.extend_from_slice(&2u32.to_le_bytes()); // ncmds
        bytes.extend_from_slice(&(command_size as u32).to_le_bytes()); // sizeofcmds
        bytes.extend_from_slice(&0u32.to_le_bytes()); // flags
        bytes.extend_from_slice(&0u32.to_le_bytes()); // reserved

        bytes.extend_from_slice(&LC_SEGMENT_64.to_le_bytes());
        bytes.extend_from_slice(&(segment_command_size as u32).to_le_bytes());
        push_fixed_cstr(&mut bytes, "__TEXT", 16);
        bytes.extend_from_slice(&base_vmaddr.to_le_bytes());
        bytes.extend_from_slice(&(filesize as u64).to_le_bytes()); // vmsize
        bytes.extend_from_slice(&0u64.to_le_bytes()); // fileoff
        bytes.extend_from_slice(&(filesize as u64).to_le_bytes()); // filesize
        bytes.extend_from_slice(&0i32.to_le_bytes()); // maxprot
        bytes.extend_from_slice(&0i32.to_le_bytes()); // initprot
        bytes.extend_from_slice(&3u32.to_le_bytes()); // nsects
        bytes.extend_from_slice(&0u32.to_le_bytes()); // flags

        push_section_64(
            &mut bytes,
            "__text",
            "__TEXT",
            text_vmaddr,
            text.len() as u64,
            text_offset,
            S_ATTR_PURE_INSTRUCTIONS,
        );
        push_section_64(
            &mut bytes,
            "__data",
            "__DATA",
            data_vmaddr,
            data.len() as u64,
            data_offset,
            0,
        );
        push_section_64(
            &mut bytes,
            "__cstring",
            "__TEXT",
            cstring_vmaddr,
            cstring.len() as u64,
            cstring_offset,
            0,
        );

        bytes.extend_from_slice(&LC_FUNCTION_STARTS.to_le_bytes());
        bytes.extend_from_slice(&(LINKEDIT_DATA_COMMAND_SIZE as u32).to_le_bytes());
        bytes.extend_from_slice(&(function_starts_offset as u32).to_le_bytes());
        bytes.extend_from_slice(&(function_starts.len() as u32).to_le_bytes());

        bytes.resize(text_offset, 0);
        bytes.extend_from_slice(&text);
        bytes.resize(data_offset, 0);
        bytes.append(&mut data);
        bytes.resize(cstring_offset, 0);
        bytes.extend_from_slice(&cstring);
        bytes.resize(function_starts_offset, 0);
        bytes.extend_from_slice(&function_starts);
        bytes
    }

    fn synthetic_macho_with_console_table_entry(command: &str, description: &str) -> Vec<u8> {
        let segment_command_size = SEGMENT_COMMAND_64_SIZE + (3 * SECTION_64_SIZE);
        let command_size = segment_command_size + LINKEDIT_DATA_COMMAND_SIZE;
        let text_offset = 0x200usize;
        let helper_offset = 0x280usize;
        let data_offset = 0x320usize;
        let cstring_offset = 0x400usize;
        let function_starts_offset = 0x520usize;
        let base_vmaddr = 0x1_0000_0000u64;
        let text_vmaddr = base_vmaddr + text_offset as u64;
        let helper_vmaddr = base_vmaddr + helper_offset as u64;
        let data_vmaddr = base_vmaddr + data_offset as u64;
        let cstring_vmaddr = base_vmaddr + cstring_offset as u64;
        let description_vmaddr = cstring_vmaddr + command.len() as u64 + 1;
        let mut cstring = command.as_bytes().to_vec();
        cstring.push(0);
        cstring.extend_from_slice(description.as_bytes());
        cstring.push(0);
        let data = vec![0u8; 0x40];

        let mut function_starts = Vec::new();
        push_uleb128(&mut function_starts, text_offset as u64);
        push_uleb128(&mut function_starts, (helper_offset - text_offset) as u64);
        push_uleb128(&mut function_starts, 0);

        let command_load =
            i32::try_from(cstring_vmaddr as i128 - (text_vmaddr as i128 + 7)).unwrap();
        let command_store =
            i32::try_from(data_vmaddr as i128 - ((text_vmaddr + 7) as i128 + 7)).unwrap();
        let description_load =
            i32::try_from(description_vmaddr as i128 - ((text_vmaddr + 14) as i128 + 7)).unwrap();
        let description_store =
            i32::try_from((data_vmaddr + 8) as i128 - ((text_vmaddr + 21) as i128 + 7)).unwrap();
        let immediate_store =
            i32::try_from((data_vmaddr + 0x10) as i128 - ((text_vmaddr + 28) as i128 + 6)).unwrap();
        let register_store =
            i32::try_from((data_vmaddr + 0x18) as i128 - ((text_vmaddr + 48) as i128 + 7)).unwrap();
        let rsi_load =
            i32::try_from(data_vmaddr as i128 - ((text_vmaddr + 55) as i128 + 7)).unwrap();
        let call_vmaddr = text_vmaddr + 0x41;
        let call_displacement =
            i32::try_from(helper_vmaddr as i128 - (call_vmaddr as i128 + 5)).unwrap();

        let mut text = vec![0x48, 0x8d, 0x05];
        text.extend_from_slice(&command_load.to_le_bytes());
        text.extend_from_slice(&[0x48, 0x89, 0x05]);
        text.extend_from_slice(&command_store.to_le_bytes());
        text.extend_from_slice(&[0x48, 0x8d, 0x05]);
        text.extend_from_slice(&description_load.to_le_bytes());
        text.extend_from_slice(&[0x48, 0x89, 0x05]);
        text.extend_from_slice(&description_store.to_le_bytes());
        text.extend_from_slice(&[0xc7, 0x05]);
        text.extend_from_slice(&immediate_store.to_le_bytes());
        text.extend_from_slice(&3i32.to_le_bytes());
        text.extend_from_slice(&[0x49, 0xbf]);
        text.extend_from_slice(&0x1122_3344_5566_7788i64.to_le_bytes());
        text.extend_from_slice(&[0x4c, 0x89, 0x3d]);
        text.extend_from_slice(&register_store.to_le_bytes());
        text.extend_from_slice(&[0x48, 0x8d, 0x35]);
        text.extend_from_slice(&rsi_load.to_le_bytes());
        text.extend_from_slice(&[0x48, 0x89, 0xdf, 0xe8]);
        text.extend_from_slice(&call_displacement.to_le_bytes());
        text.resize(helper_offset - text_offset, 0x90);
        text.push(0xc3);

        let filesize = function_starts_offset + function_starts.len();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(MH_MAGIC_64_LE);
        bytes.extend_from_slice(CPU_TYPE_X86_64_LE);
        bytes.extend_from_slice(&0u32.to_le_bytes()); // cpusubtype
        bytes.extend_from_slice(&2u32.to_le_bytes()); // MH_EXECUTE
        bytes.extend_from_slice(&2u32.to_le_bytes()); // ncmds
        bytes.extend_from_slice(&(command_size as u32).to_le_bytes()); // sizeofcmds
        bytes.extend_from_slice(&0u32.to_le_bytes()); // flags
        bytes.extend_from_slice(&0u32.to_le_bytes()); // reserved

        bytes.extend_from_slice(&LC_SEGMENT_64.to_le_bytes());
        bytes.extend_from_slice(&(segment_command_size as u32).to_le_bytes());
        push_fixed_cstr(&mut bytes, "__TEXT", 16);
        bytes.extend_from_slice(&base_vmaddr.to_le_bytes());
        bytes.extend_from_slice(&(filesize as u64).to_le_bytes()); // vmsize
        bytes.extend_from_slice(&0u64.to_le_bytes()); // fileoff
        bytes.extend_from_slice(&(filesize as u64).to_le_bytes()); // filesize
        bytes.extend_from_slice(&0i32.to_le_bytes()); // maxprot
        bytes.extend_from_slice(&0i32.to_le_bytes()); // initprot
        bytes.extend_from_slice(&3u32.to_le_bytes()); // nsects
        bytes.extend_from_slice(&0u32.to_le_bytes()); // flags

        push_section_64(
            &mut bytes,
            "__text",
            "__TEXT",
            text_vmaddr,
            text.len() as u64,
            text_offset,
            S_ATTR_PURE_INSTRUCTIONS,
        );
        push_section_64(
            &mut bytes,
            "__data",
            "__DATA",
            data_vmaddr,
            data.len() as u64,
            data_offset,
            0,
        );
        push_section_64(
            &mut bytes,
            "__cstring",
            "__TEXT",
            cstring_vmaddr,
            cstring.len() as u64,
            cstring_offset,
            0,
        );

        bytes.extend_from_slice(&LC_FUNCTION_STARTS.to_le_bytes());
        bytes.extend_from_slice(&(LINKEDIT_DATA_COMMAND_SIZE as u32).to_le_bytes());
        bytes.extend_from_slice(&(function_starts_offset as u32).to_le_bytes());
        bytes.extend_from_slice(&(function_starts.len() as u32).to_le_bytes());

        bytes.resize(text_offset, 0);
        bytes.extend_from_slice(&text);
        bytes.resize(data_offset, 0);
        bytes.extend_from_slice(&data);
        bytes.resize(cstring_offset, 0);
        bytes.extend_from_slice(&cstring);
        bytes.resize(function_starts_offset, 0);
        bytes.extend_from_slice(&function_starts);
        bytes
    }

    fn push_section_64(
        bytes: &mut Vec<u8>,
        sectname: &str,
        segname: &str,
        addr: u64,
        size: u64,
        offset: usize,
        flags: u32,
    ) {
        push_fixed_cstr(bytes, sectname, 16);
        push_fixed_cstr(bytes, segname, 16);
        bytes.extend_from_slice(&addr.to_le_bytes());
        bytes.extend_from_slice(&size.to_le_bytes());
        bytes.extend_from_slice(&(offset as u32).to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes()); // align
        bytes.extend_from_slice(&0u32.to_le_bytes()); // reloff
        bytes.extend_from_slice(&0u32.to_le_bytes()); // nreloc
        bytes.extend_from_slice(&flags.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes()); // reserved1
        bytes.extend_from_slice(&0u32.to_le_bytes()); // reserved2
        bytes.extend_from_slice(&0u32.to_le_bytes()); // reserved3
    }

    fn push_fixed_cstr(bytes: &mut Vec<u8>, value: &str, len: usize) {
        let mut fixed = vec![0u8; len];
        let raw = value.as_bytes();
        fixed[..raw.len()].copy_from_slice(raw);
        bytes.extend_from_slice(&fixed);
    }

    fn push_uleb128(bytes: &mut Vec<u8>, mut value: u64) {
        loop {
            let mut byte = (value & 0x7f) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            bytes.push(byte);
            if value == 0 {
                break;
            }
        }
    }

    #[test]
    fn exposes_stable_c_abi_probe_symbols() {
        assert_eq!(m2tweop_macos_runtime_abi_version(), 1);
        let name = unsafe { CStr::from_ptr(m2tweop_macos_runtime_name()) };
        let triple = unsafe { CStr::from_ptr(m2tweop_macos_runtime_target_triple()) };
        assert_eq!(name.to_str().unwrap(), "m2tweop-macos");
        assert_eq!(triple.to_str().unwrap(), "x86_64-apple-darwin");
    }

    #[test]
    fn runtime_is_locked_to_feral_process_architecture() {
        assert_eq!(injection_target_arch(), ProcessArchitecture::X86_64);
        assert_eq!(runtime_target_triple(), "x86_64-apple-darwin");
    }

    #[test]
    fn launch_argv_keeps_feral_mod_argument_shape() {
        let argv = dyld_insert_launch_argv(
            PathBuf::from("/Steam/Medieval II Total War.app"),
            "mods/AGO_V3",
        );
        assert_eq!(
            argv,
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
    fn dyld_launch_argv_passes_insert_library_environment() {
        let argv = dyld_insert_launch_argv_with_runtime(
            PathBuf::from("/Steam/Medieval II Total War.app"),
            "mods/AGO_V3",
            PathBuf::from("/tmp/libm2tweop_macos.dylib"),
            PathBuf::from("/tmp/m2tweop.log"),
        );

        assert_eq!(
            argv,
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

    #[test]
    fn parses_feral_feature_mod_argument_from_process_args() {
        assert_eq!(
            feral_mod_arg_from_args([
                "Medieval II Total War".to_owned(),
                "--features.mod=mods/AGO_V3".to_owned(),
            ]),
            Some("mods/AGO_V3".to_owned())
        );
        assert_eq!(
            feral_mod_arg_from_args(["Medieval II Total War".to_owned()]),
            None
        );
    }

    #[test]
    fn load_marker_writes_architecture_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.log");

        write_load_marker_from_args(
            path.clone(),
            [
                "Medieval II Total War".to_owned(),
                "--features.mod=mods/AGO_V3".to_owned(),
            ],
        )
        .unwrap();

        let log = read_log(&path);
        assert!(log.contains("loaded name=m2tweop-macos"));
        assert!(log.contains("abi=1"));
        assert!(log.contains("target=x86_64-apple-darwin"));
        assert!(log.contains("mod=mods/AGO_V3"));
        assert!(log.contains("contracts=18"));
        assert!(log.contains("implemented=15"));
        assert!(log.contains("native_hooks=3"));
        assert!(log.contains("runtime_ready name=m2tweop-macos"));
        assert!(log.contains("plugin=mods/AGO_V3/eopData/eopScripts"));
        assert!(log.contains("backend=macos-feral"));
    }

    #[test]
    fn hook_probe_detects_x86_64_macho_and_command_anchors() {
        let bytes = synthetic_macho_with_segment(
            CPU_TYPE_X86_64_LE,
            b"set_event_counter\0console_command\0reset_display\0message_collation_set\0disable_shortcuts\0call_object_shortcut\0N6SCRIPT17SET_EVENT_COUNTERE\0documentation/console_commands.txt\0",
        );

        let probe = MacOsHookProbe::from_bytes(&bytes);
        let set_event_counter = probe
            .required_command_anchors
            .iter()
            .find(|anchor| anchor.name == "set_event_counter")
            .unwrap();

        assert_eq!(probe.architecture, ProcessArchitecture::X86_64);
        assert!(probe.all_required_command_anchors_present());
        assert!(probe.has_script_command_anchor_set());
        assert!(probe.has_console_command_anchor_set());
        assert!(set_event_counter.file_offset.is_some());
        assert_eq!(
            set_event_counter.unslid_vmaddr,
            set_event_counter
                .file_offset
                .map(|offset| 0x1_0000_0000u64 + offset as u64)
        );
        assert_eq!(
            probe.verdict(),
            MacOsHookProbeVerdict::ReadyForAddressMapping
        );
    }

    #[test]
    fn hook_probe_maps_rip_relative_code_xrefs_to_anchor_strings() {
        let bytes = synthetic_macho_with_text_xref_to_cstring("set_event_counter");

        let probe = MacOsHookProbe::from_bytes(&bytes);
        let set_event_counter = probe
            .required_command_anchors
            .iter()
            .find(|anchor| anchor.name == "set_event_counter")
            .unwrap();

        assert_eq!(probe.architecture, ProcessArchitecture::X86_64);
        assert_eq!(set_event_counter.file_offset, Some(0x300));
        assert_eq!(set_event_counter.unslid_vmaddr, Some(0x1_0000_0300));
        assert_eq!(set_event_counter.rip_relative_xrefs.len(), 1);
        assert_eq!(
            set_event_counter.rip_relative_xrefs[0],
            RipRelativeXref {
                source_section: "__TEXT,__text".to_owned(),
                displacement_file_offset: 0x203,
                displacement_vmaddr: 0x1_0000_0203,
                instruction: Some(RipRelativeInstruction {
                    kind: RipRelativeInstructionKind::Lea,
                    start_file_offset: 0x200,
                    start_vmaddr: 0x1_0000_0200,
                    length: 7,
                    reg_operand: Some("rdi".to_owned()),
                    opcode_bytes: vec![0x48, 0x8d, 0x3d],
                }),
                nearby_relative_calls: vec![RelativeCall {
                    call_file_offset: 0x209,
                    call_vmaddr: 0x1_0000_0209,
                    target_vmaddr: 0x1_0000_0260,
                    target_function_start_vmaddr: Some(0x1_0000_0260),
                    target_next_function_start_vmaddr: None,
                    offset_from_xref_instruction_start: Some(9),
                    direct_argument_xrefs: vec![CallArgumentXref {
                        argument_index: 1,
                        register: "rdi".to_owned(),
                        source_section: "__TEXT,__text".to_owned(),
                        displacement_file_offset: 0x203,
                        displacement_vmaddr: 0x1_0000_0203,
                        instruction: Some(RipRelativeInstruction {
                            kind: RipRelativeInstructionKind::Lea,
                            start_file_offset: 0x200,
                            start_vmaddr: 0x1_0000_0200,
                            length: 7,
                            reg_operand: Some("rdi".to_owned()),
                            opcode_bytes: vec![0x48, 0x8d, 0x3d],
                        }),
                        target_file_offset: 0x300,
                        target_vmaddr: 0x1_0000_0300,
                        target_section: "__TEXT,__cstring".to_owned(),
                        target_preview: "set_event_counter".to_owned(),
                    }],
                    argument_setups: vec![CallArgumentSetup {
                        argument_index: 1,
                        register: "rdi".to_owned(),
                        source_kind: CallArgumentSetupKind::RipRelativeAddress,
                        source_register: None,
                        source_section: "__TEXT,__text".to_owned(),
                        instruction_file_offset: 0x200,
                        instruction_vmaddr: 0x1_0000_0200,
                        opcode_bytes: vec![0x48, 0x8d, 0x3d],
                        target_file_offset: Some(0x300),
                        target_vmaddr: Some(0x1_0000_0300),
                        target_section: Some("__TEXT,__cstring".to_owned()),
                        target_preview: Some("set_event_counter".to_owned()),
                    }],
                    staged_string_xrefs: Vec::new(),
                    table_entry_candidate: None,
                }],
                function_start_vmaddr: Some(0x1_0000_0200),
                next_function_start_vmaddr: Some(0x1_0000_0260),
                offset_from_function_start: Some(3),
            }
        );
    }

    #[test]
    fn hook_probe_classifies_candidate_helper_function_bodies_from_call_targets() {
        let bytes =
            synthetic_macho_with_helper_body("set_event_counter", "helper_marker_for_tests");

        let probe = MacOsHookProbe::from_bytes(&bytes);
        let helper = probe
            .candidate_helper_functions
            .iter()
            .find(|helper| helper.target_vmaddr == 0x1_0000_0260)
            .expect("root command xref should call helper body");

        assert_eq!(helper.observed_call_sites, 1);
        assert_eq!(helper.anchor_names, vec!["set_event_counter"]);
        assert_eq!(helper.function_start_vmaddr, Some(0x1_0000_0260));
        assert_eq!(helper.next_function_start_vmaddr, Some(0x1_0000_02a0));
        assert_eq!(helper.function_file_offset, Some(0x260));
        assert_eq!(helper.function_byte_len, Some(0x40));
        assert_eq!(helper.rip_relative_string_xrefs.len(), 1);
        assert_eq!(
            helper.rip_relative_string_xrefs[0],
            FunctionStringXref {
                source_section: "__TEXT,__text".to_owned(),
                displacement_file_offset: 0x263,
                displacement_vmaddr: 0x1_0000_0263,
                instruction: Some(RipRelativeInstruction {
                    kind: RipRelativeInstructionKind::Lea,
                    start_file_offset: 0x260,
                    start_vmaddr: 0x1_0000_0260,
                    length: 7,
                    reg_operand: Some("rsi".to_owned()),
                    opcode_bytes: vec![0x48, 0x8d, 0x35],
                }),
                target_file_offset: 0x412,
                target_vmaddr: 0x1_0000_0412,
                target_section: "__TEXT,__cstring".to_owned(),
                target_preview: "helper_marker_for_tests".to_owned(),
            }
        );
        assert_eq!(
            helper.relative_calls,
            vec![FunctionRelativeCall {
                call_file_offset: 0x268,
                call_vmaddr: 0x1_0000_0268,
                target_vmaddr: 0x1_0000_02a0,
                target_function_start_vmaddr: Some(0x1_0000_02a0),
                target_next_function_start_vmaddr: None,
                offset_from_function_start: Some(8),
            }]
        );
        assert_eq!(
            helper.register_moves,
            vec![FunctionRegisterMove {
                destination_register: "rbx".to_owned(),
                source_register: "rdi".to_owned(),
                instruction_file_offset: 0x26d,
                instruction_vmaddr: 0x1_0000_026d,
                opcode_bytes: vec![0x48, 0x89, 0xfb],
            }]
        );
        assert_eq!(
            helper.memory_accesses,
            vec![
                FunctionMemoryAccess {
                    access_kind: FunctionMemoryAccessKind::Read,
                    argument_index: Some(1),
                    base_register: "rdi".to_owned(),
                    value_register: "rdx".to_owned(),
                    displacement: 0x0c,
                    width_bits: 32,
                    instruction_file_offset: 0x270,
                    instruction_vmaddr: 0x1_0000_0270,
                    opcode_bytes: vec![0x8b, 0x57, 0x0c],
                },
                FunctionMemoryAccess {
                    access_kind: FunctionMemoryAccessKind::Read,
                    argument_index: Some(2),
                    base_register: "rsi".to_owned(),
                    value_register: "r12".to_owned(),
                    displacement: 0x08,
                    width_bits: 64,
                    instruction_file_offset: 0x273,
                    instruction_vmaddr: 0x1_0000_0273,
                    opcode_bytes: vec![0x4c, 0x8b, 0x66, 0x08],
                },
            ]
        );
    }

    #[test]
    fn hook_probe_classifies_staged_string_store_before_helper_call() {
        let bytes = synthetic_macho_with_staged_rax_store_before_call("reset_display");

        let probe = MacOsHookProbe::from_bytes(&bytes);
        let reset_display = probe
            .required_command_anchors
            .iter()
            .find(|anchor| anchor.name == "reset_display")
            .unwrap();
        let call = &reset_display.rip_relative_xrefs[0].nearby_relative_calls[0];

        assert!(call.direct_argument_xrefs.is_empty());
        assert_eq!(call.staged_string_xrefs.len(), 1);
        assert_eq!(call.staged_string_xrefs[0].register, "rax");
        assert_eq!(call.staged_string_xrefs[0].target_preview, "reset_display");
        assert_eq!(call.staged_string_xrefs[0].store_target_file_offset, 0x300);
        assert_eq!(
            call.staged_string_xrefs[0].store_target_section,
            "__DATA,__data"
        );
    }

    #[test]
    fn hook_probe_classifies_console_table_entry_fields_before_helper_call() {
        let bytes = synthetic_macho_with_console_table_entry(
            "reset_display",
            "reset_display:\nForces display reset",
        );

        let probe = MacOsHookProbe::from_bytes(&bytes);
        let reset_display = probe
            .required_command_anchors
            .iter()
            .find(|anchor| anchor.name == "reset_display")
            .unwrap();
        let call = &reset_display.rip_relative_xrefs[0].nearby_relative_calls[0];
        let table_entry = call
            .table_entry_candidate
            .as_ref()
            .expect("staged console strings should form a table entry");

        assert_eq!(table_entry.entry_base_vmaddr, 0x1_0000_0320);
        assert_eq!(table_entry.entry_section, "__DATA,__data");
        assert_eq!(table_entry.string_fields.len(), 2);
        assert_eq!(table_entry.string_fields[0].field_offset, 0);
        assert_eq!(table_entry.string_fields[0].preview, "reset_display");
        assert_eq!(table_entry.string_fields[1].field_offset, 8);
        assert_eq!(
            table_entry.string_fields[1].preview,
            "reset_display:\\nForces display reset"
        );
        assert_eq!(table_entry.immediate_fields.len(), 1);
        assert_eq!(table_entry.immediate_fields[0].field_offset, 0x10);
        assert_eq!(table_entry.immediate_fields[0].value_i32, 3);
        assert_eq!(table_entry.register_fields.len(), 1);
        assert_eq!(table_entry.register_fields[0].field_offset, 0x18);
        assert_eq!(table_entry.register_fields[0].register, "r15");
        assert_eq!(
            table_entry.register_fields[0].constant_i64,
            Some(0x1122_3344_5566_7788)
        );
        assert_eq!(call.argument_setups.len(), 2);
        assert_eq!(call.argument_setups[0].argument_index, 1);
        assert_eq!(call.argument_setups[0].register, "rdi");
        assert_eq!(
            call.argument_setups[0].source_register.as_deref(),
            Some("rbx")
        );
        assert_eq!(call.argument_setups[1].argument_index, 2);
        assert_eq!(call.argument_setups[1].register, "rsi");
        assert_eq!(call.argument_setups[1].target_vmaddr, Some(0x1_0000_0320));
        assert_eq!(
            call.argument_setups[1].target_section.as_deref(),
            Some("__DATA,__data")
        );
    }

    #[test]
    fn hook_plan_identifies_console_table_registration_helper_from_static_evidence() {
        let probe = focused_probe_with_helpers(
            vec![relative_call_with_console_table_evidence(0x1004_c27a0)],
            vec![candidate_console_table_helper()],
        );

        let plan = probe.feral_native_hook_plan();
        assert_eq!(plan.status, FeralNativeHookPlanStatus::IncompleteEvidence);
        let signature = plan
            .helper_signatures
            .iter()
            .find(|signature| signature.kind == FeralHelperSignatureKind::ConsoleTableRegistration)
            .expect("console table helper evidence should be classified");

        assert_eq!(signature.target_vmaddr, 0x1004_c27a0);
        assert_eq!(signature.confidence, FeralHelperSignatureConfidence::Medium);
        assert_eq!(
            signature.arguments,
            vec![
                FeralHelperArgumentRole {
                    argument_index: 1,
                    register: "rdi",
                    role: FeralHelperArgumentRoleKind::ConsoleContext,
                },
                FeralHelperArgumentRole {
                    argument_index: 2,
                    register: "rsi",
                    role: FeralHelperArgumentRoleKind::ConsoleTableBase,
                },
            ]
        );
        assert!(signature
            .evidence
            .contains(&FeralHelperSignatureEvidence::BodyAliasesRbxFromRdi));
        assert!(signature.evidence.contains(
            &FeralHelperSignatureEvidence::BodyReadsArgumentField {
                argument_index: 1,
                displacement: 0x0c,
                width_bits: 32,
            }
        ));
        assert!(signature.evidence.contains(
            &FeralHelperSignatureEvidence::BodyReadsArgumentField {
                argument_index: 2,
                displacement: 0x08,
                width_bits: 64,
            }
        ));
    }

    #[test]
    fn hook_plan_reaches_ready_for_shim_design_when_both_helper_families_are_identified() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence(0x1002_bf6b0),
                relative_call_with_console_table_evidence(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );

        let plan = probe.feral_native_hook_plan();

        assert_eq!(plan.status, FeralNativeHookPlanStatus::ReadyForShimDesign);
        assert_eq!(plan.helper_signatures.len(), 2);
        assert!(plan.helper_signatures.iter().any(|signature| {
            signature.kind == FeralHelperSignatureKind::CommandRegistration
                && signature
                    .arguments
                    .iter()
                    .any(|arg| arg.role == FeralHelperArgumentRoleKind::CommandNameCString)
                && signature
                    .arguments
                    .iter()
                    .any(|arg| arg.role == FeralHelperArgumentRoleKind::HandlerFunction)
        }));
        assert!(plan.helper_signatures.iter().any(|signature| {
            signature.kind == FeralHelperSignatureKind::ConsoleTableRegistration
                && signature
                    .arguments
                    .iter()
                    .any(|arg| arg.role == FeralHelperArgumentRoleKind::ConsoleTableBase)
        }));
    }

    #[test]
    fn native_command_catalog_extracts_script_command_dispatch_targets() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );

        let catalog = probe.feral_native_command_catalog();

        assert_eq!(
            catalog.status,
            FeralNativeCommandCatalogStatus::ReadyForStaticDispatchPlanning
        );
        assert_eq!(
            catalog.script_commands,
            vec![FeralScriptCommandRegistration {
                command_name: "set_event_counter".to_owned(),
                helper_target_vmaddr: 0x1002_bf6b0,
                call_site_vmaddr: 0x1001_1871f,
                registration_context_vmaddr: None,
                handler_vmaddr: 0x1001_0d670,
            }]
        );
    }

    #[test]
    fn native_command_catalog_extracts_console_table_entries_for_non_inline_detours() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );

        let catalog = probe.feral_native_command_catalog();

        assert_eq!(
            catalog.status,
            FeralNativeCommandCatalogStatus::ReadyForStaticDispatchPlanning
        );
        assert_eq!(
            catalog.console_commands,
            vec![FeralConsoleCommandTableEntry {
                command_name: "reset_display".to_owned(),
                description: Some("reset_display:\\nForces display reset".to_owned()),
                helper_target_vmaddr: 0x1004_c27a0,
                call_site_vmaddr: 0x1004_db5ca,
                table_base_vmaddr: 0x103a_84c28,
                table_section: "__DATA,__common".to_owned(),
                name_field_offset: Some(0),
                description_field_offset: Some(8),
                immediate_fields: Vec::new(),
                register_fields: vec![TableRegisterField {
                    field_offset: 0x10,
                    store_file_offset: 0x4db5b8,
                    store_vmaddr: 0x1004_db5b8,
                    register: "rax".to_owned(),
                    constant_i64: Some(-4_294_967_281),
                }],
            }]
        );
    }

    #[test]
    fn catalog_data_seam_plan_accepts_writable_script_contexts_and_console_tables() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_macho_with_text_and_data_protection(
            0x01 | 0x04,
            0x01 | 0x04,
            0x01 | 0x02 | 0x04,
            0x01 | 0x02,
        );

        let data_seam_plan = probe.feral_catalog_data_seam_plan(&bytes);

        assert_eq!(
            data_seam_plan.status,
            FeralCatalogDataSeamPlanStatus::ReadyForLiveDataSeamValidation
        );
        assert_eq!(data_seam_plan.targets.len(), 2);
        assert!(data_seam_plan.targets.iter().all(|target| {
            target.segment_name.as_deref() == Some("__DATA")
                && target.segment_max_protection == Some(0x01 | 0x02 | 0x04)
                && target.segment_initial_protection == Some(0x01 | 0x02)
                && target.status == FeralCatalogDataSeamTargetStatus::WritableDataSegment
        }));
        assert!(data_seam_plan.targets.iter().any(|target| {
            target.command_name == "set_event_counter"
                && target.kind == FeralCatalogDataSeamTargetKind::ScriptRegistrationContext
                && target.static_vmaddr == 0x103a_09647
        }));
        assert!(data_seam_plan.targets.iter().any(|target| {
            target.command_name == "reset_display"
                && target.kind == FeralCatalogDataSeamTargetKind::ConsoleTableBase
                && target.static_vmaddr == 0x103a_84c28
        }));
    }

    #[test]
    fn dispatch_data_layout_plan_links_source_contracts_to_writable_feral_seams() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_macho_with_text_and_data_protection(
            0x01 | 0x04,
            0x01 | 0x04,
            0x01 | 0x02 | 0x04,
            0x01 | 0x02,
        );

        let layout_plan = probe.feral_dispatch_data_layout_plan(&bytes);

        assert_eq!(
            layout_plan.status,
            FeralDispatchDataLayoutPlanStatus::ReadyForBackendRoutingDesign
        );
        assert_eq!(
            layout_plan
                .source_contracts
                .iter()
                .map(|contract| contract.lua_path)
                .collect::<Vec<_>>(),
            vec![
                "M2TWEOP.callConsole",
                "M2TWEOP.scriptCommand",
                "M2TWEOP.setScriptCounter",
            ]
        );
        assert_eq!(layout_plan.script_commands.len(), 1);
        let script = &layout_plan.script_commands[0];
        assert_eq!(
            script.status,
            FeralScriptCommandDispatchLayoutStatus::ReadyForBackendRoutingDesign
        );
        assert_eq!(script.command_name, "set_event_counter");
        assert_eq!(script.registration_context_vmaddr, Some(0x103a_09647));
        assert_eq!(
            script.registration_context_segment.as_deref(),
            Some("__DATA")
        );
        assert!(script.registration_context_writable);
        assert_eq!(script.handler_vmaddr, 0x1001_0d670);
        assert_eq!(
            script.source_contract_lua_paths,
            vec!["M2TWEOP.scriptCommand", "M2TWEOP.setScriptCounter"]
        );

        assert_eq!(layout_plan.console_commands.len(), 1);
        let console = &layout_plan.console_commands[0];
        assert_eq!(
            console.status,
            FeralConsoleCommandDispatchLayoutStatus::ReadyForBackendRoutingDesign
        );
        assert_eq!(console.command_name, "reset_display");
        assert_eq!(console.table_base_vmaddr, 0x103a_84c28);
        assert!(console.table_base_writable);
        assert_eq!(console.name_field_offset, Some(0));
        assert_eq!(console.description_field_offset, Some(8));
        assert_eq!(console.register_field_offsets, vec![0x10]);
        assert_eq!(
            console.source_contract_lua_paths,
            vec!["M2TWEOP.callConsole"]
        );
    }

    #[test]
    fn dispatch_data_layout_plan_marks_missing_script_contexts_as_partial() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_macho_with_text_and_data_protection(
            0x01 | 0x04,
            0x01 | 0x04,
            0x01 | 0x02 | 0x04,
            0x01 | 0x02,
        );

        let layout_plan = probe.feral_dispatch_data_layout_plan(&bytes);

        assert_eq!(
            layout_plan.status,
            FeralDispatchDataLayoutPlanStatus::PartialDispatchLayouts
        );
        assert_eq!(
            layout_plan.script_commands[0].status,
            FeralScriptCommandDispatchLayoutStatus::MissingRegistrationContext
        );
        assert_eq!(
            layout_plan.console_commands[0].status,
            FeralConsoleCommandDispatchLayoutStatus::ReadyForBackendRoutingDesign
        );
    }

    #[test]
    fn native_api_dispatch_route_maps_call_console_to_console_table_base() {
        let layout_plan = ready_dispatch_layout_plan_for_tests();

        let route = layout_plan.route_native_api_call("M2TWEOP.callConsole", "reset_display");

        assert_eq!(
            route.status,
            FeralNativeApiDispatchRouteStatus::ReadyForGuardedBackendDispatch
        );
        assert_eq!(route.lua_path, "M2TWEOP.callConsole");
        assert_eq!(route.command_name, "reset_display");
        assert_eq!(
            route.native_entrypoint_kind,
            Some(FeralNativeEntrypointKind::ConsoleCommand)
        );
        assert_eq!(route.static_data_vmaddr, Some(0x103a_84c28));
        assert_eq!(route.handler_vmaddr, None);
        assert_eq!(route.helper_target_vmaddr, Some(0x1004_c27a0));
        assert!(route
            .source_upstream
            .is_some_and(|source| source.contains("gameHelpers.cpp:192-218")));
    }

    #[test]
    fn native_api_dispatch_route_maps_script_counter_fallback_to_set_event_counter() {
        let layout_plan = ready_dispatch_layout_plan_for_tests();

        let route = layout_plan.route_native_api_call("M2TWEOP.setScriptCounter", "IgnoredCounter");

        assert_eq!(
            route.status,
            FeralNativeApiDispatchRouteStatus::ReadyForGuardedBackendDispatch
        );
        assert_eq!(route.lua_path, "M2TWEOP.setScriptCounter");
        assert_eq!(route.command_name, "set_event_counter");
        assert_eq!(
            route.native_entrypoint_kind,
            Some(FeralNativeEntrypointKind::ScriptCommand)
        );
        assert_eq!(route.static_data_vmaddr, Some(0x103a_09647));
        assert_eq!(route.handler_vmaddr, Some(0x1001_0d670));
        assert_eq!(route.helper_target_vmaddr, Some(0x1002_bf6b0));
        assert!(route
            .source_upstream
            .is_some_and(|source| source.contains("gameHelpers.cpp:248-264")));
    }

    #[test]
    fn native_api_dispatch_route_keeps_unknown_native_commands_explicit() {
        let layout_plan = ready_dispatch_layout_plan_for_tests();

        let route = layout_plan.route_native_api_call("M2TWEOP.callConsole", "season");

        assert_eq!(
            route.status,
            FeralNativeApiDispatchRouteStatus::UnknownCommand
        );
        assert_eq!(route.lua_path, "M2TWEOP.callConsole");
        assert_eq!(route.command_name, "season");
        assert_eq!(
            route.native_entrypoint_kind,
            Some(FeralNativeEntrypointKind::ConsoleCommand)
        );
        assert_eq!(route.static_data_vmaddr, None);
    }

    #[test]
    fn runtime_native_api_dispatch_route_applies_slide_to_console_data_and_helper() {
        let slide = 0x2222_0000_i64;
        let (layout_plan, runtime_data_plan) =
            ready_dispatch_layout_and_runtime_data_plan_for_tests(slide);
        let static_route =
            layout_plan.route_native_api_call("M2TWEOP.callConsole", "reset_display");

        let runtime_route = static_route.with_runtime_data_seams(&runtime_data_plan);

        assert_eq!(
            runtime_route.status,
            FeralRuntimeNativeApiDispatchRouteStatus::ReadyForGuardedBackendDispatch
        );
        assert_eq!(runtime_route.static_data_vmaddr, Some(0x103a_84c28));
        assert_eq!(
            runtime_route.runtime_data_vmaddr,
            Some(0x103a_84c28 + slide as u64)
        );
        assert_eq!(runtime_route.handler_runtime_vmaddr, None);
        assert_eq!(
            runtime_route.helper_runtime_vmaddr,
            Some(0x1004_c27a0 + slide as u64)
        );
        assert_eq!(runtime_route.observed_data_bytes, vec![0x42; 64]);
    }

    #[test]
    fn runtime_native_api_dispatch_route_applies_slide_to_script_handler() {
        let slide = 0x2222_0000_i64;
        let (layout_plan, runtime_data_plan) =
            ready_dispatch_layout_and_runtime_data_plan_for_tests(slide);
        let static_route =
            layout_plan.route_native_api_call("M2TWEOP.setScriptCounter", "IgnoredCounter");

        let runtime_route = static_route.with_runtime_data_seams(&runtime_data_plan);

        assert_eq!(
            runtime_route.status,
            FeralRuntimeNativeApiDispatchRouteStatus::ReadyForGuardedBackendDispatch
        );
        assert_eq!(runtime_route.static_data_vmaddr, Some(0x103a_09647));
        assert_eq!(
            runtime_route.runtime_data_vmaddr,
            Some(0x103a_09647 + slide as u64)
        );
        assert_eq!(
            runtime_route.handler_runtime_vmaddr,
            Some(0x1001_0d670 + slide as u64)
        );
        assert_eq!(
            runtime_route.helper_runtime_vmaddr,
            Some(0x1002_bf6b0 + slide as u64)
        );
        assert_eq!(runtime_route.observed_data_bytes, vec![0x42; 16]);
    }

    #[test]
    fn runtime_native_api_dispatch_route_rejects_missing_live_data_bytes() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_macho_with_text_and_data_protection(
            0x01 | 0x04,
            0x01 | 0x04,
            0x01 | 0x02 | 0x04,
            0x01 | 0x02,
        );
        let layout_plan = probe.feral_dispatch_data_layout_plan(&bytes);
        let static_route =
            layout_plan.route_native_api_call("M2TWEOP.callConsole", "reset_display");
        let runtime_data_plan =
            probe.feral_runtime_catalog_data_seam_plan_with_reader(&bytes, 0, |vmaddr, len| {
                if vmaddr == 0x103a_09647 {
                    Some(vec![0x42; len])
                } else {
                    None
                }
            });

        let runtime_route = static_route.with_runtime_data_seams(&runtime_data_plan);

        assert_eq!(
            runtime_route.status,
            FeralRuntimeNativeApiDispatchRouteStatus::RuntimeDataSeamMissing
        );
        assert_eq!(runtime_route.runtime_data_vmaddr, Some(0x103a_84c28));
        assert!(runtime_route.observed_data_bytes.is_empty());
    }

    #[test]
    fn console_command_call_plan_preserves_upstream_error_buffer_contract() {
        let slide = 0x2222_0000_i64;
        let (layout_plan, runtime_data_plan) =
            ready_dispatch_layout_and_runtime_data_plan_for_tests(slide);
        let runtime_route = layout_plan
            .route_native_api_call("M2TWEOP.callConsole", "reset_display")
            .with_runtime_data_seams(&runtime_data_plan);

        let call_plan = runtime_route.console_command_call_plan("");

        assert_eq!(
            call_plan.status,
            FeralConsoleCommandCallPlanStatus::ReadyForGuardedExecutor
        );
        assert_eq!(call_plan.command_name, "reset_display");
        assert_eq!(call_plan.args, "");
        assert_eq!(
            call_plan.runtime_table_base_vmaddr,
            Some(0x103a_84c28 + slide as u64)
        );
        assert_eq!(
            call_plan.helper_runtime_vmaddr,
            Some(0x1004_c27a0 + slide as u64)
        );
        assert_eq!(call_plan.error_buffer_len, 100);
        assert_eq!(call_plan.fallback_error, "error");
        assert!(call_plan
            .source_upstream
            .is_some_and(|source| source.contains("gameHelpers.cpp:192-218")));
    }

    #[test]
    fn console_command_executor_returns_native_error_buffer_like_upstream() {
        let slide = 0x2222_0000_i64;
        let (layout_plan, runtime_data_plan) =
            ready_dispatch_layout_and_runtime_data_plan_for_tests(slide);
        let call_plan = layout_plan
            .route_native_api_call("M2TWEOP.callConsole", "reset_display")
            .with_runtime_data_seams(&runtime_data_plan)
            .console_command_call_plan("");
        let observed_call = std::cell::RefCell::new(None::<(String, String, usize)>);

        let report =
            feral_execute_console_command_call_plan(&call_plan, |command, args, buffer| {
                observed_call.replace(Some((command.to_owned(), args.to_owned(), buffer.len())));
                buffer[..2].copy_from_slice(b"ok");
                true
            })
            .expect("ready console command plan should execute through injected closure");

        assert_eq!(
            *observed_call.borrow(),
            Some(("reset_display".to_owned(), String::new(), 100))
        );
        assert_eq!(
            report.status,
            FeralConsoleCommandCallReportStatus::ReturnedErrorBuffer
        );
        assert!(report.native_returned);
        assert_eq!(report.error_string, "ok");
    }

    #[test]
    fn console_command_executor_falls_back_to_error_when_buffer_stays_empty() {
        let slide = 0x2222_0000_i64;
        let (layout_plan, runtime_data_plan) =
            ready_dispatch_layout_and_runtime_data_plan_for_tests(slide);
        let call_plan = layout_plan
            .route_native_api_call("M2TWEOP.callConsole", "reset_display")
            .with_runtime_data_seams(&runtime_data_plan)
            .console_command_call_plan("ignored");

        let report =
            feral_execute_console_command_call_plan(&call_plan, |_command, _args, _buffer| false)
                .expect("upstream still returns fallback string after native false/no buffer");

        assert_eq!(
            report.status,
            FeralConsoleCommandCallReportStatus::ReturnedFallbackError
        );
        assert!(!report.native_returned);
        assert_eq!(report.error_string, "error");
        assert_eq!(report.args, "ignored");
    }

    #[test]
    fn console_command_executor_rejects_non_console_or_not_ready_routes() {
        let slide = 0x2222_0000_i64;
        let (layout_plan, runtime_data_plan) =
            ready_dispatch_layout_and_runtime_data_plan_for_tests(slide);
        let script_call_plan = layout_plan
            .route_native_api_call("M2TWEOP.setScriptCounter", "IgnoredCounter")
            .with_runtime_data_seams(&runtime_data_plan)
            .console_command_call_plan("SomeCounter 25");

        assert_eq!(
            script_call_plan.status,
            FeralConsoleCommandCallPlanStatus::UnsupportedNativeEntrypoint
        );
        assert_eq!(
            feral_execute_console_command_call_plan(&script_call_plan, |_, _, _| true),
            Err(FeralConsoleCommandCallError::PlanNotReady {
                status: FeralConsoleCommandCallPlanStatus::UnsupportedNativeEntrypoint,
            })
        );

        let unknown_call_plan = layout_plan
            .route_native_api_call("M2TWEOP.callConsole", "season")
            .with_runtime_data_seams(&runtime_data_plan)
            .console_command_call_plan("winter");
        assert_eq!(
            unknown_call_plan.status,
            FeralConsoleCommandCallPlanStatus::RuntimeRouteNotReady
        );
    }

    #[test]
    fn script_command_call_plan_preserves_upstream_fake_text_shape() {
        let slide = 0x2222_0000_i64;
        let (layout_plan, runtime_data_plan) =
            ready_dispatch_layout_and_runtime_data_plan_for_tests(slide);
        let runtime_route = layout_plan
            .route_native_api_call("M2TWEOP.setScriptCounter", "IgnoredCounter")
            .with_runtime_data_seams(&runtime_data_plan);

        let call_plan = runtime_route.script_command_call_plan("SomeCounter 25");

        assert_eq!(
            call_plan.status,
            FeralScriptCommandCallPlanStatus::ReadyForGuardedExecutor
        );
        assert_eq!(call_plan.command_name, "set_event_counter");
        assert_eq!(call_plan.args, "SomeCounter 25");
        assert_eq!(call_plan.full_command, "set_event_counter SomeCounter 25");
        assert_eq!(
            call_plan.fake_text_start_offset,
            "set_event_counter".len() + 0x8
        );
        assert_eq!(
            call_plan.runtime_registration_context_vmaddr,
            Some(0x103a_09647 + slide as u64)
        );
        assert_eq!(
            call_plan.handler_runtime_vmaddr,
            Some(0x1001_0d670 + slide as u64)
        );
        assert_eq!(
            call_plan.helper_runtime_vmaddr,
            Some(0x1002_bf6b0 + slide as u64)
        );
        assert!(call_plan
            .source_upstream
            .is_some_and(|source| source.contains("gameHelpers.cpp:248-264")));
    }

    #[test]
    fn script_command_executor_reports_native_result_without_lua_return_value() {
        let slide = 0x2222_0000_i64;
        let (layout_plan, runtime_data_plan) =
            ready_dispatch_layout_and_runtime_data_plan_for_tests(slide);
        let call_plan = layout_plan
            .route_native_api_call("M2TWEOP.setScriptCounter", "IgnoredCounter")
            .with_runtime_data_seams(&runtime_data_plan)
            .script_command_call_plan("SomeCounter 25");
        let observed = std::cell::RefCell::new(None::<(String, String, String, usize)>);

        let report = feral_execute_script_command_call_plan(&call_plan, |plan| {
            observed.replace(Some((
                plan.command_name.clone(),
                plan.args.clone(),
                plan.full_command.clone(),
                plan.fake_text_start_offset,
            )));
            true
        })
        .expect("ready script command plan should execute through injected closure");

        assert_eq!(
            *observed.borrow(),
            Some((
                "set_event_counter".to_owned(),
                "SomeCounter 25".to_owned(),
                "set_event_counter SomeCounter 25".to_owned(),
                "set_event_counter".len() + 0x8,
            ))
        );
        assert_eq!(
            report.status,
            FeralScriptCommandCallReportStatus::NativeExecuted
        );
        assert_eq!(report.full_command, "set_event_counter SomeCounter 25");
    }

    #[test]
    fn script_command_executor_rejects_console_or_not_ready_routes() {
        let slide = 0x2222_0000_i64;
        let (layout_plan, runtime_data_plan) =
            ready_dispatch_layout_and_runtime_data_plan_for_tests(slide);
        let console_call_plan = layout_plan
            .route_native_api_call("M2TWEOP.callConsole", "reset_display")
            .with_runtime_data_seams(&runtime_data_plan)
            .script_command_call_plan("");

        assert_eq!(
            console_call_plan.status,
            FeralScriptCommandCallPlanStatus::UnsupportedNativeEntrypoint
        );
        assert_eq!(
            feral_execute_script_command_call_plan(&console_call_plan, |_| true),
            Err(FeralScriptCommandCallError::PlanNotReady {
                status: FeralScriptCommandCallPlanStatus::UnsupportedNativeEntrypoint,
            })
        );

        let unknown_call_plan = layout_plan
            .route_native_api_call("M2TWEOP.scriptCommand", "missing_command")
            .with_runtime_data_seams(&runtime_data_plan)
            .script_command_call_plan("");
        assert_eq!(
            unknown_call_plan.status,
            FeralScriptCommandCallPlanStatus::RuntimeRouteNotReady
        );
    }

    #[test]
    fn native_call_abi_plan_models_script_handler_without_claiming_console_executor() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_macho_with_script_handler_body();

        let abi_plan = probe.feral_native_call_abi_plan(&bytes);

        assert_eq!(
            abi_plan.status,
            FeralNativeCallAbiPlanStatus::PartialAbiEvidence
        );
        let script = abi_plan
            .script_handlers
            .iter()
            .find(|handler| handler.command_name == "set_event_counter")
            .expect("set_event_counter handler ABI should be modeled");
        assert_eq!(
            script.status,
            FeralScriptCommandHandlerAbiStatus::ReadyForGuardedParserExecutorDesign
        );
        assert_eq!(script.handler_vmaddr, 0x1001_0d670);
        assert_eq!(script.function_file_offset, Some(0x10d670));
        assert_eq!(script.parser_argument_register.as_deref(), Some("rdi"));
        assert_eq!(
            script.parser_argument_saved_register.as_deref(),
            Some("r14")
        );
        assert!(script.relative_call_count >= 1);
        assert_eq!(
            script.source_contract_lua_paths,
            vec!["M2TWEOP.scriptCommand", "M2TWEOP.setScriptCounter"]
        );
        assert_eq!(
            abi_plan.console_dispatcher.status,
            FeralConsoleDispatcherAbiStatus::RegistrationHelperOnlyDispatcherUnresolved
        );
        assert_eq!(
            abi_plan.console_dispatcher.registration_helper_vmaddr,
            Some(0x1004_c27a0)
        );
    }

    #[test]
    fn native_call_abi_plan_refuses_script_handler_without_parser_argument_evidence() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_macho_with_text_and_data_protection(
            0x01 | 0x04,
            0x01 | 0x04,
            0x01 | 0x02 | 0x04,
            0x01 | 0x02,
        );

        let abi_plan = probe.feral_native_call_abi_plan(&bytes);

        let script = abi_plan
            .script_handlers
            .iter()
            .find(|handler| handler.command_name == "set_event_counter")
            .expect("set_event_counter handler should still be reported");
        assert_eq!(
            script.status,
            FeralScriptCommandHandlerAbiStatus::MissingParserArgumentEvidence
        );
        assert_eq!(script.parser_argument_register, None);
        assert_eq!(script.parser_argument_saved_register, None);
        assert_eq!(script.relative_call_count, 0);
    }

    #[test]
    fn script_command_object_factory_abi_models_set_event_counter_object_shape() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_macho_with_script_handler_body();

        let object_abi = probe.feral_script_command_object_factory_abi(&bytes, "set_event_counter");

        assert_eq!(
            object_abi.status,
            FeralScriptCommandObjectFactoryAbiStatus::ReadyForGuardedObjectFactoryDesign
        );
        assert_eq!(object_abi.handler_vmaddr, Some(0x1001_0d670));
        assert_eq!(object_abi.allocation_size_bytes, Some(0x48));
        assert_eq!(object_abi.allocation_helper_vmaddr, Some(0x101a_4c4d9));
        assert_eq!(object_abi.object_register.as_deref(), Some("rbx"));
        assert_eq!(object_abi.constructor_helper_vmaddr, Some(0x1002_bf7c0));
        assert_eq!(object_abi.vtable_field_offset, Some(0));
        assert_eq!(object_abi.parsed_value_field_offset, Some(0x40));
        assert_eq!(object_abi.return_register.as_deref(), Some("rax"));
        assert_eq!(
            object_abi.source_contract_lua_paths,
            vec!["M2TWEOP.scriptCommand", "M2TWEOP.setScriptCounter"]
        );
    }

    #[test]
    fn script_command_object_factory_abi_stays_not_ready_without_value_field_write() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let mut bytes = patchable_helper_macho_with_script_handler_body();
        bytes[0x10d6af..0x10d6b3].fill(0x90);

        let object_abi = probe.feral_script_command_object_factory_abi(&bytes, "set_event_counter");

        assert_eq!(
            object_abi.status,
            FeralScriptCommandObjectFactoryAbiStatus::MissingParsedValueWriteEvidence
        );
        assert_eq!(object_abi.allocation_size_bytes, Some(0x48));
        assert_eq!(object_abi.allocation_helper_vmaddr, Some(0x101a_4c4d9));
        assert_eq!(object_abi.constructor_helper_vmaddr, Some(0x1002_bf7c0));
        assert_eq!(object_abi.parsed_value_field_offset, None);
    }

    #[test]
    fn script_command_object_factory_abi_requires_allocation_helper_call() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let mut bytes = patchable_helper_macho_with_script_handler_body();
        bytes[0x10d692..0x10d697].fill(0x90);

        let object_abi = probe.feral_script_command_object_factory_abi(&bytes, "set_event_counter");

        assert_eq!(
            object_abi.status,
            FeralScriptCommandObjectFactoryAbiStatus::MissingAllocationHelperEvidence
        );
        assert_eq!(object_abi.allocation_size_bytes, Some(0x48));
        assert_eq!(object_abi.allocation_helper_vmaddr, None);
    }

    #[test]
    fn script_command_object_factory_abi_keeps_unknown_command_explicit() {
        let probe = focused_probe_with_helpers(Vec::new(), Vec::new());
        let bytes = patchable_helper_macho_with_script_handler_body();

        let object_abi = probe.feral_script_command_object_factory_abi(&bytes, "missing");

        assert_eq!(
            object_abi.status,
            FeralScriptCommandObjectFactoryAbiStatus::UnknownCommand
        );
        assert_eq!(object_abi.command_name, "missing");
    }

    #[test]
    fn script_parser_input_abi_projects_upstream_fake_text_layout_to_feral_x86_64() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_macho_with_script_handler_body();

        let parser_abi = probe.feral_script_parser_input_abi(&bytes, "set_event_counter");

        assert_eq!(
            parser_abi.status,
            FeralScriptParserInputAbiStatus::ReadyForGuardedParserInputLayoutDesign
        );
        assert_eq!(parser_abi.projected_size_bytes, 0x48);
        assert_eq!(parser_abi.text_buffer_offset, 0);
        assert_eq!(parser_abi.byte_size_offset, 0x08);
        assert_eq!(parser_abi.end_string_offset, 0x10);
        assert_eq!(parser_abi.unicode_pointer_pointer_offset, 0x18);
        assert_eq!(parser_abi.current_read_offset, 0x20);
        assert_eq!(parser_abi.current_line_offset, 0x28);
        assert_eq!(parser_abi.line_number_offset, 0x30);
        assert_eq!(parser_abi.class_pointer_offset, 0x40);
        assert_eq!(
            parser_abi.observed_access_offsets,
            vec![0x10, 0x20, 0x30, 0x38, 0x40]
        );
        assert!(parser_abi
            .unresolved_runtime_fields
            .contains(&"unicodePointerPointer/createUniString"));
    }

    #[test]
    fn script_parser_input_abi_requires_feral_access_evidence() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let mut bytes = patchable_helper_macho_with_script_handler_body();
        bytes[0x23fe00..0x23fe04].fill(0x90);

        let parser_abi = probe.feral_script_parser_input_abi(&bytes, "set_event_counter");

        assert_eq!(
            parser_abi.status,
            FeralScriptParserInputAbiStatus::MissingRequiredParserAccessEvidence
        );
        assert!(!parser_abi.observed_access_offsets.contains(&0x10));
        assert!(parser_abi.observed_access_offsets.contains(&0x20));
    }

    #[test]
    fn script_parser_input_abi_stays_not_ready_when_object_factory_is_not_ready() {
        let probe = focused_probe_with_helpers(Vec::new(), Vec::new());
        let bytes = patchable_helper_macho_with_script_handler_body();

        let parser_abi = probe.feral_script_parser_input_abi(&bytes, "missing");

        assert_eq!(
            parser_abi.status,
            FeralScriptParserInputAbiStatus::ObjectFactoryAbiNotReady
        );
        assert!(parser_abi.observed_access_offsets.is_empty());
    }

    #[test]
    fn script_parser_path_abi_identifies_unicode_path_helper_chain() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_macho_with_script_handler_body();

        let path_abi = probe.feral_script_parser_path_abi(&bytes, "set_event_counter");

        assert_eq!(
            path_abi.status,
            FeralScriptParserPathAbiStatus::ReadyForGuardedUnicodePathDesign
        );
        assert_eq!(path_abi.constructor_helper_vmaddr, Some(0x1002_bf7c0));
        assert_eq!(path_abi.script_path_helper_vmaddr, Some(0x1002_3f8b0));
        assert_eq!(
            path_abi.object_path_assign_helper_vmaddr,
            Some(0x1002_3f210)
        );
        assert_eq!(path_abi.unicode_pointer_pointer_offset, 0x18);
        assert_eq!(path_abi.object_script_path_field_offset, Some(0x18));
        assert!(path_abi
            .unresolved_live_requirements
            .contains(&"obtain unicodePointerPointer via Feral createUniString(\"luaCommand\")"));
    }

    #[test]
    fn script_parser_path_abi_requires_script_path_helper_evidence() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let mut bytes = patchable_helper_macho_with_script_handler_body();
        bytes[0x23f8b0..0x23f8b8].fill(0x90);

        let path_abi = probe.feral_script_parser_path_abi(&bytes, "set_event_counter");

        assert_eq!(
            path_abi.status,
            FeralScriptParserPathAbiStatus::MissingScriptPathHelperEvidence
        );
        assert_eq!(path_abi.constructor_helper_vmaddr, Some(0x1002_bf7c0));
        assert_eq!(path_abi.script_path_helper_vmaddr, None);
        assert_eq!(path_abi.object_path_assign_helper_vmaddr, None);
    }

    #[test]
    fn script_parser_path_abi_requires_object_path_assignment_evidence() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let mut bytes = patchable_helper_macho_with_script_handler_body();
        bytes[0x2bf7e4..0x2bf7e9].fill(0x90);

        let path_abi = probe.feral_script_parser_path_abi(&bytes, "set_event_counter");

        assert_eq!(
            path_abi.status,
            FeralScriptParserPathAbiStatus::MissingObjectPathAssignHelperEvidence
        );
        assert_eq!(path_abi.constructor_helper_vmaddr, Some(0x1002_bf7c0));
        assert_eq!(path_abi.script_path_helper_vmaddr, Some(0x1002_3f8b0));
        assert_eq!(path_abi.object_path_assign_helper_vmaddr, None);
    }

    #[test]
    fn script_parser_path_abi_stays_not_ready_without_object_factory() {
        let probe = focused_probe_with_helpers(Vec::new(), Vec::new());
        let bytes = patchable_helper_macho_with_script_handler_body();

        let path_abi = probe.feral_script_parser_path_abi(&bytes, "missing");

        assert_eq!(
            path_abi.status,
            FeralScriptParserPathAbiStatus::ObjectFactoryAbiNotReady
        );
        assert_eq!(path_abi.command_name, "missing");
        assert_eq!(path_abi.constructor_helper_vmaddr, None);
        assert_eq!(path_abi.script_path_helper_vmaddr, None);
    }

    #[test]
    fn script_parser_unicode_string_abi_identifies_reader_helpers() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_macho_with_script_handler_body();

        let string_abi = probe.feral_script_parser_unicode_string_abi(&bytes, "set_event_counter");

        assert_eq!(
            string_abi.status,
            FeralScriptParserUnicodeStringAbiStatus::ReadyForGuardedUnicodeStringReaderDesign
        );
        assert_eq!(string_abi.script_path_helper_vmaddr, Some(0x1002_3f8b0));
        assert_eq!(string_abi.unicode_pointer_pointer_offset, 0x18);
        assert_eq!(string_abi.length_helper_vmaddr, Some(0x1002_40330));
        assert_eq!(string_abi.buffer_helper_vmaddr, Some(0x1002_402b0));
        assert_eq!(string_abi.path_helper_relative_call_count, 3);
        assert!(string_abi
            .unresolved_live_requirements
            .contains(&"construct a live Feral-compatible unicode string object"));
    }

    #[test]
    fn script_parser_unicode_string_abi_requires_buffer_helper_evidence() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let mut bytes = patchable_helper_macho_with_script_handler_body();
        bytes[0x23f8c7..0x23f8cc].fill(0x90);

        let string_abi = probe.feral_script_parser_unicode_string_abi(&bytes, "set_event_counter");

        assert_eq!(
            string_abi.status,
            FeralScriptParserUnicodeStringAbiStatus::MissingBufferHelperEvidence
        );
        assert_eq!(string_abi.length_helper_vmaddr, Some(0x1002_40330));
        assert_eq!(string_abi.buffer_helper_vmaddr, None);
    }

    #[test]
    fn script_parser_unicode_string_abi_stays_not_ready_without_path_abi() {
        let probe = focused_probe_with_helpers(Vec::new(), Vec::new());
        let bytes = patchable_helper_macho_with_script_handler_body();

        let string_abi = probe.feral_script_parser_unicode_string_abi(&bytes, "missing");

        assert_eq!(
            string_abi.status,
            FeralScriptParserUnicodeStringAbiStatus::ParserPathAbiNotReady
        );
        assert_eq!(string_abi.command_name, "missing");
        assert_eq!(string_abi.script_path_helper_vmaddr, None);
    }

    #[test]
    fn script_parser_unicode_string_construction_plan_materializes_lua_command_reader_bytes() {
        let unicode_pointer_pointer_vmaddr = 0x7200_0000_u64;
        let unicode_string_object_vmaddr = 0x7200_1000_u64;
        let string_abi = ready_script_parser_unicode_string_abi_for_tests();

        let construction = string_abi.lua_command_construction_plan(
            Some(unicode_pointer_pointer_vmaddr),
            Some(unicode_string_object_vmaddr),
        );

        assert_eq!(
            construction.status,
            FeralScriptParserUnicodeStringConstructionStatus::ReadyForGuardedUnicodeStringAllocation
        );
        assert_eq!(construction.path, "luaCommand");
        assert_eq!(
            construction.unicode_pointer_pointer_vmaddr,
            Some(unicode_pointer_pointer_vmaddr)
        );
        assert_eq!(
            construction.unicode_string_object_vmaddr,
            Some(unicode_string_object_vmaddr)
        );
        assert_eq!(
            read_u64_le(&construction.pointer_pointer_bytes, 0),
            Some(unicode_string_object_vmaddr)
        );
        assert_eq!(
            construction.allocation_size_bytes,
            ("luaCommand".len() + 6 + 4) * 2
        );
        assert_eq!(construction.unicode_string_object_bytes.len(), 40);
        assert_eq!(
            read_u16_le(
                &construction.unicode_string_object_bytes,
                FERAL_INLINE_UNICODE_REFCOUNT_OFFSET
            ),
            Some(1)
        );
        assert_eq!(
            read_u16_le(
                &construction.unicode_string_object_bytes,
                FERAL_INLINE_UNICODE_LENGTH_OFFSET
            ),
            Some("luaCommand".encode_utf16().count() as u16)
        );
        assert_eq!(
            read_u16_le(
                &construction.unicode_string_object_bytes,
                FERAL_INLINE_UNICODE_CAPACITY_OFFSET
            ),
            Some("luaCommand".encode_utf16().count() as u16)
        );
        assert_eq!(
            utf16_nul_string_from_bytes(
                &construction.unicode_string_object_bytes,
                construction.buffer_offset
            ),
            Some("luaCommand".to_owned())
        );
        assert!(construction.unresolved_live_requirements.contains(
            &"allocate/copy unicode pointer-pointer and object bytes in live process memory"
        ));
    }

    #[test]
    fn script_parser_unicode_string_construction_plan_requires_ready_abi() {
        let probe = focused_probe_with_helpers(Vec::new(), Vec::new());
        let bytes = patchable_helper_macho_with_script_handler_body();
        let string_abi = probe.feral_script_parser_unicode_string_abi(&bytes, "missing");

        let construction =
            string_abi.lua_command_construction_plan(Some(0x7200_0000), Some(0x7200_1000));

        assert_eq!(
            construction.status,
            FeralScriptParserUnicodeStringConstructionStatus::UnicodeStringAbiNotReady
        );
        assert!(construction.pointer_pointer_bytes.is_empty());
        assert!(construction.unicode_string_object_bytes.is_empty());
    }

    #[test]
    fn script_parser_unicode_string_construction_plan_requires_pointer_pointer_address() {
        let string_abi = ready_script_parser_unicode_string_abi_for_tests();

        let construction = string_abi.lua_command_construction_plan(None, Some(0x7200_1000));

        assert_eq!(
            construction.status,
            FeralScriptParserUnicodeStringConstructionStatus::MissingPointerPointerAddress
        );
        assert_eq!(construction.unicode_pointer_pointer_vmaddr, None);
        assert!(construction.pointer_pointer_bytes.is_empty());
    }

    #[test]
    fn script_parser_unicode_string_construction_plan_requires_object_address() {
        let string_abi = ready_script_parser_unicode_string_abi_for_tests();

        let construction = string_abi.lua_command_construction_plan(Some(0x7200_0000), Some(0));

        assert_eq!(
            construction.status,
            FeralScriptParserUnicodeStringConstructionStatus::MissingStringObjectAddress
        );
        assert_eq!(construction.unicode_string_object_vmaddr, Some(0));
        assert!(construction.unicode_string_object_bytes.is_empty());
    }

    #[test]
    fn script_command_registry_abi_identifies_global_registry_and_live_lookup_requirements() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_macho_with_script_handler_body();

        let registry_abi = probe.feral_script_command_registry_abi(&bytes, "set_event_counter");

        assert_eq!(
            registry_abi.status,
            FeralScriptCommandRegistryAbiStatus::ReadyForLiveRegistryLookupDesign
        );
        assert_eq!(registry_abi.helper_target_vmaddr, Some(0x1002_bf6b0));
        assert_eq!(
            registry_abi.global_registry_pointer_vmaddr,
            Some(0x103a_230a8)
        );
        assert_eq!(registry_abi.registry_header_allocation_size, Some(0x28));
        assert_eq!(registry_abi.registry_entries_allocation_size, Some(0xf0));
        assert_eq!(registry_abi.initial_entry_capacity, Some(10));
        assert_eq!(registry_abi.entry_stride_bytes, Some(0x18));
        assert_eq!(
            registry_abi.registration_insert_helper_vmaddr,
            Some(0x1002_befd0)
        );
        assert_eq!(registry_abi.registration_context_vmaddr, Some(0x103a_09647));
        assert_eq!(registry_abi.handler_factory_vmaddr, Some(0x1001_0d670));
        assert_eq!(registry_abi.parser_class_pointer_offset, 0x40);
        assert!(registry_abi
            .unresolved_live_requirements
            .contains(&"read live global registry pointer"));
    }

    #[test]
    fn script_command_registry_abi_requires_global_pointer_load_store_evidence() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let mut bytes = patchable_helper_macho_with_script_handler_body();
        bytes[0x2bf6c5..0x2bf6cc].fill(0x90);
        bytes[0x2bf6e0..0x2bf6e7].fill(0x90);

        let registry_abi = probe.feral_script_command_registry_abi(&bytes, "set_event_counter");

        assert_eq!(
            registry_abi.status,
            FeralScriptCommandRegistryAbiStatus::MissingGlobalRegistryPointerEvidence
        );
        assert_eq!(registry_abi.global_registry_pointer_vmaddr, None);
        assert_eq!(registry_abi.registry_header_allocation_size, Some(0x28));
        assert_eq!(
            registry_abi.registration_insert_helper_vmaddr,
            Some(0x1002_befd0)
        );
    }

    #[test]
    fn script_command_registry_abi_stays_not_ready_when_parser_input_is_not_ready() {
        let probe = focused_probe_with_helpers(Vec::new(), Vec::new());
        let bytes = patchable_helper_macho_with_script_handler_body();

        let registry_abi = probe.feral_script_command_registry_abi(&bytes, "missing");

        assert_eq!(
            registry_abi.status,
            FeralScriptCommandRegistryAbiStatus::ParserInputAbiNotReady
        );
        assert_eq!(registry_abi.command_name, "missing");
        assert_eq!(registry_abi.global_registry_pointer_vmaddr, None);
    }

    #[test]
    fn runtime_script_command_registry_plan_reads_live_global_registry_pointer() {
        let registry_abi = ready_script_command_registry_abi_for_tests();
        let slide = 0x2222_0000_i64;
        let observed_registry = 0x7000_1234_0000_u64;

        let runtime_plan = registry_abi.with_runtime_reader(slide, |runtime_vmaddr, len| {
            assert_eq!(runtime_vmaddr, 0x103a_230a8 + slide as u64);
            assert_eq!(len, 8);
            Some(observed_registry.to_le_bytes().to_vec())
        });

        assert_eq!(
            runtime_plan.status,
            FeralRuntimeScriptCommandRegistryStatus::ReadyForGuardedRegistryLookup
        );
        assert_eq!(runtime_plan.command_name, "set_event_counter");
        assert_eq!(runtime_plan.image_vmaddr_slide, slide);
        assert_eq!(
            runtime_plan.static_global_registry_pointer_vmaddr,
            Some(0x103a_230a8)
        );
        assert_eq!(
            runtime_plan.runtime_global_registry_pointer_vmaddr,
            Some(0x103a_230a8 + slide as u64)
        );
        assert_eq!(
            runtime_plan.observed_live_registry_vmaddr,
            Some(observed_registry)
        );
        assert_eq!(
            runtime_plan.runtime_registration_context_vmaddr,
            Some(0x103a_09647 + slide as u64)
        );
        assert_eq!(
            runtime_plan.runtime_handler_factory_vmaddr,
            Some(0x1001_0d670 + slide as u64)
        );
        assert_eq!(runtime_plan.parser_class_pointer_offset, 0x40);
        assert!(runtime_plan
            .unresolved_live_requirements
            .contains(&"lookup command registry entry by command name"));
    }

    #[test]
    fn runtime_script_command_registry_plan_reports_missing_live_registry_pointer_bytes() {
        let registry_abi = ready_script_command_registry_abi_for_tests();

        let runtime_plan = registry_abi.with_runtime_reader(0, |runtime_vmaddr, len| {
            assert_eq!(runtime_vmaddr, 0x103a_230a8);
            assert_eq!(len, 8);
            None
        });

        assert_eq!(
            runtime_plan.status,
            FeralRuntimeScriptCommandRegistryStatus::MissingLiveGlobalRegistryPointerBytes
        );
        assert_eq!(
            runtime_plan.runtime_global_registry_pointer_vmaddr,
            Some(0x103a_230a8)
        );
        assert_eq!(runtime_plan.observed_live_registry_vmaddr, None);
    }

    #[test]
    fn runtime_script_command_registry_plan_rejects_short_live_registry_pointer_read() {
        let registry_abi = ready_script_command_registry_abi_for_tests();

        let runtime_plan =
            registry_abi.with_runtime_reader(0, |_runtime_vmaddr, _len| Some(vec![0x41; 7]));

        assert_eq!(
            runtime_plan.status,
            FeralRuntimeScriptCommandRegistryStatus::MissingLiveGlobalRegistryPointerBytes
        );
        assert_eq!(runtime_plan.observed_live_registry_vmaddr, None);
    }

    #[test]
    fn runtime_script_command_registry_plan_rejects_empty_live_registry_pointer() {
        let registry_abi = ready_script_command_registry_abi_for_tests();

        let runtime_plan =
            registry_abi.with_runtime_reader(0, |_runtime_vmaddr, _len| Some(vec![0; 8]));

        assert_eq!(
            runtime_plan.status,
            FeralRuntimeScriptCommandRegistryStatus::EmptyLiveGlobalRegistryPointer
        );
        assert_eq!(runtime_plan.observed_live_registry_vmaddr, Some(0));
    }

    #[test]
    fn runtime_script_command_registry_plan_rejects_invalid_image_slide() {
        let registry_abi = ready_script_command_registry_abi_for_tests();

        let runtime_plan = registry_abi.with_runtime_reader(-0x2000_00000_i64, |_, _| {
            panic!("runtime memory must not be read after invalid slide")
        });

        assert_eq!(
            runtime_plan.status,
            FeralRuntimeScriptCommandRegistryStatus::InvalidImageSlide
        );
        assert_eq!(runtime_plan.runtime_global_registry_pointer_vmaddr, None);
        assert_eq!(runtime_plan.observed_live_registry_vmaddr, None);
    }

    #[test]
    fn runtime_script_command_registry_plan_requires_ready_static_registry_abi() {
        let registry_abi = FeralScriptCommandRegistryAbiPlan {
            status: FeralScriptCommandRegistryAbiStatus::ParserInputAbiNotReady,
            command_name: "missing".to_owned(),
            helper_target_vmaddr: None,
            global_registry_pointer_vmaddr: None,
            registry_header_allocation_size: None,
            registry_entries_allocation_size: None,
            initial_entry_capacity: None,
            entry_stride_bytes: None,
            registration_insert_helper_vmaddr: None,
            registration_context_vmaddr: None,
            handler_factory_vmaddr: None,
            parser_class_pointer_offset: 0x40,
            unresolved_live_requirements: vec!["read live global registry pointer"],
            source_upstream: "M2TWEOP Code/M2TWEOP library/types/gameHelpers.cpp:456-529",
        };

        let runtime_plan = registry_abi.with_runtime_reader(0, |_, _| {
            panic!("runtime memory must not be read when static registry ABI is not ready")
        });

        assert_eq!(
            runtime_plan.status,
            FeralRuntimeScriptCommandRegistryStatus::StaticRegistryAbiNotReady
        );
        assert_eq!(runtime_plan.command_name, "missing");
        assert_eq!(runtime_plan.runtime_global_registry_pointer_vmaddr, None);
        assert_eq!(runtime_plan.observed_live_registry_vmaddr, None);
    }

    #[test]
    fn runtime_script_command_registry_lookup_resolves_script_class_payload() {
        let slide = 0x2222_0000_i64;
        let live_registry = 0x7000_1000_u64;
        let entries = 0x7000_2000_u64;
        let other_name = 0x7000_3000_u64;
        let target_name = 0x7000_3020_u64;
        let runtime_plan =
            ready_runtime_script_command_registry_plan_for_tests(slide, live_registry);
        let expected_class_pointer = 0x101c_7e19c + slide as u64;
        let expected_factory = 0x1001_0d670 + slide as u64;
        let mut memory = script_registry_memory_for_tests(
            live_registry,
            entries,
            &[
                (other_name, 0x1111, 0x2222),
                (target_name, expected_class_pointer, expected_factory),
                (0, 0, 0),
            ],
            &[
                (other_name, "other_command"),
                (target_name, "set_event_counter"),
            ],
        );
        insert_registration_context_class_pointer_for_tests(
            &mut memory,
            slide,
            expected_class_pointer,
        );

        let lookup = runtime_plan.lookup_command_class_with_reader(|vmaddr, len| {
            read_mock_live_memory(&memory, vmaddr, len)
        });

        assert_eq!(
            lookup.status,
            FeralRuntimeScriptCommandRegistryLookupStatus::ReadyForParserClassPointer
        );
        assert_eq!(lookup.command_name, "set_event_counter");
        assert_eq!(lookup.live_registry_vmaddr, Some(live_registry));
        assert_eq!(lookup.runtime_entries_vmaddr, Some(entries));
        assert_eq!(lookup.registry_capacity, Some(3));
        assert_eq!(lookup.entry_stride_bytes, 0x18);
        assert_eq!(lookup.matched_entry_index, Some(1));
        assert_eq!(lookup.runtime_entry_vmaddr, Some(entries + 0x18));
        assert_eq!(
            lookup.runtime_script_class_vmaddr,
            Some(entries + 0x18 + 0x8)
        );
        assert_eq!(
            lookup.observed_class_pointer_vmaddr,
            Some(expected_class_pointer)
        );
        assert_eq!(
            lookup.observed_handler_factory_vmaddr,
            Some(expected_factory)
        );
        assert_eq!(
            lookup.expected_class_pointer_vmaddr,
            Some(expected_class_pointer)
        );
        assert_eq!(
            lookup.expected_handler_factory_vmaddr,
            Some(expected_factory)
        );
        assert_eq!(lookup.parser_class_pointer_offset, 0x40);
        assert!(lookup
            .unresolved_live_requirements
            .contains(&"copy classPointer into parser offset 0x40"));
    }

    #[test]
    fn runtime_script_command_registry_lookup_reports_command_not_found() {
        let live_registry = 0x7000_1000_u64;
        let entries = 0x7000_2000_u64;
        let other_name = 0x7000_3000_u64;
        let runtime_plan = ready_runtime_script_command_registry_plan_for_tests(0, live_registry);
        let memory = script_registry_memory_for_tests(
            live_registry,
            entries,
            &[(other_name, 0x103a_09647, 0x1001_0d670), (0, 0, 0)],
            &[(other_name, "other_command")],
        );

        let lookup = runtime_plan.lookup_command_class_with_reader(|vmaddr, len| {
            read_mock_live_memory(&memory, vmaddr, len)
        });

        assert_eq!(
            lookup.status,
            FeralRuntimeScriptCommandRegistryLookupStatus::CommandNotFound
        );
        assert_eq!(lookup.registry_capacity, Some(2));
        assert_eq!(lookup.matched_entry_index, None);
        assert_eq!(lookup.runtime_script_class_vmaddr, None);
    }

    #[test]
    fn runtime_script_command_registry_lookup_requires_ready_runtime_plan() {
        let registry_abi = ready_script_command_registry_abi_for_tests();
        let runtime_plan = registry_abi.with_runtime_reader(0, |_vmaddr, _len| Some(vec![0; 8]));

        let lookup = runtime_plan.lookup_command_class_with_reader(|_, _| {
            panic!("registry header must not be read when runtime plan is not ready")
        });

        assert_eq!(
            lookup.status,
            FeralRuntimeScriptCommandRegistryLookupStatus::RuntimeRegistryPlanNotReady
        );
        assert_eq!(lookup.live_registry_vmaddr, None);
    }

    #[test]
    fn runtime_script_command_registry_lookup_reports_missing_header_bytes() {
        let runtime_plan = ready_runtime_script_command_registry_plan_for_tests(0, 0x7000_1000_u64);

        let lookup = runtime_plan.lookup_command_class_with_reader(|vmaddr, len| {
            assert_eq!(vmaddr, 0x7000_1000);
            assert_eq!(len, SCRIPT_REGISTRY_HEADER_BYTES);
            None
        });

        assert_eq!(
            lookup.status,
            FeralRuntimeScriptCommandRegistryLookupStatus::MissingRegistryHeaderBytes
        );
        assert_eq!(lookup.live_registry_vmaddr, Some(0x7000_1000));
    }

    #[test]
    fn runtime_script_command_registry_lookup_reports_missing_command_name_bytes() {
        let live_registry = 0x7000_1000_u64;
        let entries = 0x7000_2000_u64;
        let missing_name = 0x7000_3000_u64;
        let runtime_plan = ready_runtime_script_command_registry_plan_for_tests(0, live_registry);
        let memory = script_registry_memory_for_tests(
            live_registry,
            entries,
            &[(missing_name, 0x103a_09647, 0x1001_0d670)],
            &[],
        );

        let lookup = runtime_plan.lookup_command_class_with_reader(|vmaddr, len| {
            read_mock_live_memory(&memory, vmaddr, len)
        });

        assert_eq!(
            lookup.status,
            FeralRuntimeScriptCommandRegistryLookupStatus::MissingCommandNameBytes
        );
        assert_eq!(lookup.matched_entry_index, Some(0));
        assert_eq!(lookup.runtime_entry_vmaddr, Some(entries));
    }

    #[test]
    fn runtime_script_command_registry_lookup_does_not_require_registration_context_class_pointer()
    {
        let live_registry = 0x7000_1000_u64;
        let entries = 0x7000_2000_u64;
        let target_name = 0x7000_3000_u64;
        let runtime_plan = ready_runtime_script_command_registry_plan_for_tests(0, live_registry);
        let memory = script_registry_memory_for_tests(
            live_registry,
            entries,
            &[(target_name, 0x101c_7e19c, 0x1001_0d670)],
            &[(target_name, "set_event_counter")],
        );

        let lookup = runtime_plan.lookup_command_class_with_reader(|vmaddr, len| {
            read_mock_live_memory(&memory, vmaddr, len)
        });

        assert_eq!(
            lookup.status,
            FeralRuntimeScriptCommandRegistryLookupStatus::ReadyForParserClassPointer
        );
        assert_eq!(lookup.observed_class_pointer_vmaddr, Some(0x101c_7e19c));
        assert_eq!(lookup.expected_class_pointer_vmaddr, None);
        assert_eq!(lookup.observed_handler_factory_vmaddr, Some(0x1001_0d670));
    }

    #[test]
    fn runtime_script_command_registry_lookup_keeps_context_mismatch_diagnostic_only() {
        let live_registry = 0x7000_1000_u64;
        let entries = 0x7000_2000_u64;
        let target_name = 0x7000_3000_u64;
        let runtime_plan = ready_runtime_script_command_registry_plan_for_tests(0, live_registry);
        let mut memory = script_registry_memory_for_tests(
            live_registry,
            entries,
            &[(target_name, 0x101c_7e19c, 0x1001_0d670)],
            &[(target_name, "set_event_counter")],
        );
        insert_registration_context_class_pointer_for_tests(&mut memory, 0, 0x101c_7e1a0);

        let lookup = runtime_plan.lookup_command_class_with_reader(|vmaddr, len| {
            read_mock_live_memory(&memory, vmaddr, len)
        });

        assert_eq!(
            lookup.status,
            FeralRuntimeScriptCommandRegistryLookupStatus::ReadyForParserClassPointer
        );
        assert_eq!(lookup.observed_class_pointer_vmaddr, Some(0x101c_7e19c));
        assert_eq!(lookup.expected_class_pointer_vmaddr, Some(0x101c_7e1a0));
    }

    #[test]
    fn runtime_script_command_registry_lookup_rejects_handler_factory_mismatch() {
        let live_registry = 0x7000_1000_u64;
        let entries = 0x7000_2000_u64;
        let target_name = 0x7000_3000_u64;
        let runtime_plan = ready_runtime_script_command_registry_plan_for_tests(0, live_registry);
        let mut memory = script_registry_memory_for_tests(
            live_registry,
            entries,
            &[(target_name, 0x101c_7e19c, 0x1001_0d671)],
            &[(target_name, "set_event_counter")],
        );
        insert_registration_context_class_pointer_for_tests(&mut memory, 0, 0x101c_7e19c);

        let lookup = runtime_plan.lookup_command_class_with_reader(|vmaddr, len| {
            read_mock_live_memory(&memory, vmaddr, len)
        });

        assert_eq!(
            lookup.status,
            FeralRuntimeScriptCommandRegistryLookupStatus::HandlerFactoryMismatch
        );
        assert_eq!(lookup.observed_class_pointer_vmaddr, Some(0x101c_7e19c));
        assert_eq!(lookup.observed_handler_factory_vmaddr, Some(0x1001_0d671));
        assert_eq!(lookup.expected_handler_factory_vmaddr, Some(0x1001_0d670));
    }

    #[test]
    fn script_parser_input_construction_plan_materializes_source_projected_bytes() {
        let parser_abi = ready_script_parser_input_abi_for_tests();
        let call_plan = ready_script_command_call_plan_for_tests(0);
        let registry_lookup = ready_script_command_registry_lookup_for_tests(0);
        let text_buffer_vmaddr = 0x7100_0000_u64;
        let unicode_pointer_pointer_vmaddr = 0x7200_0000_u64;

        let construction = parser_abi.construction_plan(
            &call_plan,
            &registry_lookup,
            Some(text_buffer_vmaddr),
            Some(unicode_pointer_pointer_vmaddr),
        );

        assert_eq!(
            construction.status,
            FeralScriptParserInputConstructionStatus::ReadyForGuardedParserAllocation
        );
        assert_eq!(construction.command_name, "set_event_counter");
        assert_eq!(construction.args, "CounterName 25");
        assert_eq!(
            construction.full_command,
            "set_event_counter CounterName 25"
        );
        assert_eq!(
            construction.full_command_nul_bytes,
            b"set_event_counter CounterName 25\0"
        );
        assert_eq!(construction.projected_size_bytes, 0x48);
        assert_eq!(construction.parser_input_bytes.len(), 0x48);
        assert_eq!(
            read_u64_le(
                &construction.parser_input_bytes,
                parser_abi.text_buffer_offset
            ),
            Some(text_buffer_vmaddr)
        );
        assert_eq!(
            read_u32_le(
                &construction.parser_input_bytes,
                parser_abi.byte_size_offset
            ),
            Some(("set_event_counter".len() + 0x8) as u32)
        );
        assert_eq!(
            read_u64_le(
                &construction.parser_input_bytes,
                parser_abi.end_string_offset
            ),
            Some(text_buffer_vmaddr + construction.full_command.len() as u64)
        );
        assert_eq!(
            read_u64_le(
                &construction.parser_input_bytes,
                parser_abi.unicode_pointer_pointer_offset
            ),
            Some(unicode_pointer_pointer_vmaddr)
        );
        assert_eq!(
            read_u64_le(
                &construction.parser_input_bytes,
                parser_abi.current_read_offset
            ),
            Some(text_buffer_vmaddr)
        );
        assert_eq!(
            read_u64_le(
                &construction.parser_input_bytes,
                parser_abi.current_line_offset
            ),
            Some(text_buffer_vmaddr)
        );
        assert_eq!(
            read_u32_le(
                &construction.parser_input_bytes,
                parser_abi.line_number_offset
            ),
            Some(1)
        );
        assert_eq!(
            read_i32_le(
                &construction.parser_input_bytes,
                FERAL_FAKE_TEXT_SENTINEL_OFFSET
            ),
            Some(FERAL_FAKE_TEXT_SENTINEL_VALUE)
        );
        assert_eq!(
            read_u64_le(
                &construction.parser_input_bytes,
                FERAL_FAKE_TEXT_ZERO_SENTINEL_OFFSET
            ),
            Some(0)
        );
        assert_eq!(
            read_u64_le(
                &construction.parser_input_bytes,
                parser_abi.class_pointer_offset
            ),
            Some(0x101c_7e19c)
        );
        assert_eq!(construction.text_buffer_vmaddr, Some(text_buffer_vmaddr));
        assert_eq!(
            construction.end_string_vmaddr,
            Some(text_buffer_vmaddr + construction.full_command.len() as u64)
        );
        assert_eq!(
            construction.unicode_pointer_pointer_vmaddr,
            Some(unicode_pointer_pointer_vmaddr)
        );
        assert_eq!(construction.class_pointer_vmaddr, Some(0x101c_7e19c));
        assert_eq!(construction.script_class_vmaddr, Some(0x7000_2008));
        assert_eq!(construction.handler_factory_vmaddr, Some(0x1001_0d670));
        assert!(construction
            .unresolved_live_requirements
            .contains(&"obtain unicodePointerPointer via Feral createUniString(\"luaCommand\")"));
    }

    #[test]
    fn script_parser_input_construction_plan_requires_ready_parser_abi() {
        let probe = focused_probe_with_helpers(Vec::new(), Vec::new());
        let bytes = patchable_helper_macho_with_script_handler_body();
        let parser_abi = probe.feral_script_parser_input_abi(&bytes, "missing");
        let call_plan = ready_script_command_call_plan_for_tests(0);
        let registry_lookup = ready_script_command_registry_lookup_for_tests(0);

        let construction = parser_abi.construction_plan(
            &call_plan,
            &registry_lookup,
            Some(0x7100_0000),
            Some(0x7200_0000),
        );

        assert_eq!(
            construction.status,
            FeralScriptParserInputConstructionStatus::ParserInputAbiNotReady
        );
        assert!(construction.parser_input_bytes.is_empty());
    }

    #[test]
    fn script_parser_input_construction_plan_requires_ready_registry_lookup() {
        let parser_abi = ready_script_parser_input_abi_for_tests();
        let call_plan = ready_script_command_call_plan_for_tests(0);
        let live_registry = 0x7000_1000_u64;
        let entries = 0x7000_2000_u64;
        let other_name = 0x7000_3000_u64;
        let runtime_plan = ready_runtime_script_command_registry_plan_for_tests(0, live_registry);
        let memory = script_registry_memory_for_tests(
            live_registry,
            entries,
            &[(other_name, 0x103a_09647, 0x1001_0d670)],
            &[(other_name, "other_command")],
        );
        let registry_lookup = runtime_plan.lookup_command_class_with_reader(|vmaddr, len| {
            read_mock_live_memory(&memory, vmaddr, len)
        });

        let construction = parser_abi.construction_plan(
            &call_plan,
            &registry_lookup,
            Some(0x7100_0000),
            Some(0x7200_0000),
        );

        assert_eq!(
            construction.status,
            FeralScriptParserInputConstructionStatus::RegistryLookupNotReady
        );
        assert!(construction.parser_input_bytes.is_empty());
    }

    #[test]
    fn script_parser_input_construction_plan_requires_unicode_pointer_pointer() {
        let parser_abi = ready_script_parser_input_abi_for_tests();
        let call_plan = ready_script_command_call_plan_for_tests(0);
        let registry_lookup = ready_script_command_registry_lookup_for_tests(0);

        let construction =
            parser_abi.construction_plan(&call_plan, &registry_lookup, Some(0x7100_0000), None);

        assert_eq!(
            construction.status,
            FeralScriptParserInputConstructionStatus::MissingUnicodePointerPointerAddress
        );
        assert_eq!(construction.text_buffer_vmaddr, Some(0x7100_0000));
        assert!(construction.parser_input_bytes.is_empty());
    }

    #[test]
    fn script_parser_input_construction_plan_accepts_ready_unicode_string_construction() {
        let parser_abi = ready_script_parser_input_abi_for_tests();
        let call_plan = ready_script_command_call_plan_for_tests(0);
        let registry_lookup = ready_script_command_registry_lookup_for_tests(0);
        let unicode_pointer_pointer_vmaddr = 0x7200_0000_u64;
        let unicode_string_object_vmaddr = 0x7200_1000_u64;
        let unicode_construction = ready_script_parser_unicode_string_abi_for_tests()
            .lua_command_construction_plan(
                Some(unicode_pointer_pointer_vmaddr),
                Some(unicode_string_object_vmaddr),
            );

        let construction = parser_abi.construction_plan_with_unicode_string(
            &call_plan,
            &registry_lookup,
            Some(0x7100_0000),
            &unicode_construction,
        );

        assert_eq!(
            construction.status,
            FeralScriptParserInputConstructionStatus::ReadyForGuardedParserAllocation
        );
        assert_eq!(
            construction.unicode_pointer_pointer_vmaddr,
            Some(unicode_pointer_pointer_vmaddr)
        );
        assert_eq!(
            read_u64_le(
                &construction.parser_input_bytes,
                parser_abi.unicode_pointer_pointer_offset
            ),
            Some(unicode_pointer_pointer_vmaddr)
        );
    }

    #[test]
    fn script_parser_input_construction_plan_requires_ready_unicode_string_construction() {
        let parser_abi = ready_script_parser_input_abi_for_tests();
        let call_plan = ready_script_command_call_plan_for_tests(0);
        let registry_lookup = ready_script_command_registry_lookup_for_tests(0);
        let unicode_construction = ready_script_parser_unicode_string_abi_for_tests()
            .lua_command_construction_plan(Some(0), Some(0x7200_1000));

        let construction = parser_abi.construction_plan_with_unicode_string(
            &call_plan,
            &registry_lookup,
            Some(0x7100_0000),
            &unicode_construction,
        );

        assert_eq!(
            construction.status,
            FeralScriptParserInputConstructionStatus::UnicodeStringConstructionNotReady
        );
        assert!(construction.parser_input_bytes.is_empty());
    }

    #[test]
    fn script_command_invocation_allocation_plan_batches_source_projected_allocations() {
        let call_plan = ready_script_command_call_plan_for_tests(0);
        let parser_abi = ready_script_parser_input_abi_for_tests();
        let string_abi = ready_script_parser_unicode_string_abi_for_tests();
        let registry_lookup = ready_script_command_registry_lookup_for_tests(0);
        let base_vmaddr = 0x7100_0000_u64;

        let allocation = FeralScriptCommandInvocationAllocationPlan::from_components(
            &call_plan,
            &parser_abi,
            &string_abi,
            &registry_lookup,
            Some(base_vmaddr),
        );

        assert_eq!(
            allocation.status,
            FeralScriptCommandInvocationAllocationStatus::ReadyForGuardedInvocationAllocation
        );
        assert_eq!(allocation.command_name, "set_event_counter");
        assert_eq!(allocation.full_command, "set_event_counter CounterName 25");
        assert_eq!(allocation.allocations.len(), 4);
        assert_eq!(allocation.text_buffer_vmaddr, Some(base_vmaddr));
        assert_eq!(
            allocation.unicode_pointer_pointer_vmaddr,
            Some(base_vmaddr + 0x28)
        );
        assert_eq!(
            allocation.unicode_string_object_vmaddr,
            Some(base_vmaddr + 0x30)
        );
        assert_eq!(allocation.parser_input_vmaddr, Some(base_vmaddr + 0x58));
        assert_eq!(allocation.total_allocation_bytes, Some(0xa0));
        assert_eq!(allocation.class_pointer_vmaddr, Some(0x101c_7e19c));
        assert_eq!(allocation.script_class_vmaddr, Some(0x7000_2008));
        assert_eq!(allocation.handler_factory_vmaddr, Some(0x1001_0d670));
        assert_eq!(
            allocation.unicode_string_status,
            Some(
                FeralScriptParserUnicodeStringConstructionStatus::ReadyForGuardedUnicodeStringAllocation
            )
        );
        assert_eq!(
            allocation.parser_input_status,
            Some(FeralScriptParserInputConstructionStatus::ReadyForGuardedParserAllocation)
        );

        let text = allocation
            .allocations
            .iter()
            .find(|chunk| chunk.kind == FeralScriptCommandInvocationAllocationKind::TextBuffer)
            .expect("text buffer allocation should be present");
        assert_eq!(text.runtime_vmaddr, base_vmaddr);
        assert_eq!(text.bytes, b"set_event_counter CounterName 25\0");

        let unicode_pointer = allocation
            .allocations
            .iter()
            .find(|chunk| {
                chunk.kind == FeralScriptCommandInvocationAllocationKind::UnicodePointerPointer
            })
            .expect("unicode pointer-pointer allocation should be present");
        assert_eq!(
            read_u64_le(&unicode_pointer.bytes, 0),
            allocation.unicode_string_object_vmaddr
        );

        let unicode_object = allocation
            .allocations
            .iter()
            .find(|chunk| {
                chunk.kind == FeralScriptCommandInvocationAllocationKind::UnicodeStringObject
            })
            .expect("unicode object allocation should be present");
        assert_eq!(
            utf16_nul_string_from_bytes(&unicode_object.bytes, FERAL_INLINE_UNICODE_BUFFER_OFFSET),
            Some("luaCommand".to_owned())
        );

        let parser = allocation
            .allocations
            .iter()
            .find(|chunk| chunk.kind == FeralScriptCommandInvocationAllocationKind::ParserInput)
            .expect("parser input allocation should be present");
        assert_eq!(
            read_u64_le(&parser.bytes, parser_abi.text_buffer_offset),
            allocation.text_buffer_vmaddr
        );
        assert_eq!(
            read_u64_le(&parser.bytes, parser_abi.unicode_pointer_pointer_offset),
            allocation.unicode_pointer_pointer_vmaddr
        );
        assert_eq!(
            read_u64_le(&parser.bytes, parser_abi.class_pointer_offset),
            allocation.class_pointer_vmaddr
        );
        assert!(allocation.unresolved_live_requirements.contains(
            &"copy allocation bytes into live Feral-owned memory before invoking the handler"
        ));
    }

    #[test]
    fn script_command_invocation_allocation_plan_requires_allocation_base() {
        let allocation = FeralScriptCommandInvocationAllocationPlan::from_components(
            &ready_script_command_call_plan_for_tests(0),
            &ready_script_parser_input_abi_for_tests(),
            &ready_script_parser_unicode_string_abi_for_tests(),
            &ready_script_command_registry_lookup_for_tests(0),
            None,
        );

        assert_eq!(
            allocation.status,
            FeralScriptCommandInvocationAllocationStatus::MissingAllocationBaseAddress
        );
        assert!(allocation.allocations.is_empty());
        assert_eq!(allocation.total_allocation_bytes, None);
    }

    #[test]
    fn script_command_invocation_allocation_plan_requires_ready_parser_input() {
        let call_plan = ready_script_command_call_plan_for_tests(0);
        let parser_abi = ready_script_parser_input_abi_for_tests();
        let string_abi = ready_script_parser_unicode_string_abi_for_tests();
        let live_registry = 0x7000_1000_u64;
        let entries = 0x7000_2000_u64;
        let other_name = 0x7000_3000_u64;
        let runtime_plan = ready_runtime_script_command_registry_plan_for_tests(0, live_registry);
        let memory = script_registry_memory_for_tests(
            live_registry,
            entries,
            &[(other_name, 0x103a_09647, 0x1001_0d670)],
            &[(other_name, "other_command")],
        );
        let registry_lookup = runtime_plan.lookup_command_class_with_reader(|vmaddr, len| {
            read_mock_live_memory(&memory, vmaddr, len)
        });

        let allocation = FeralScriptCommandInvocationAllocationPlan::from_components(
            &call_plan,
            &parser_abi,
            &string_abi,
            &registry_lookup,
            Some(0x7100_0000),
        );

        assert_eq!(
            allocation.status,
            FeralScriptCommandInvocationAllocationStatus::ParserInputConstructionNotReady
        );
        assert_eq!(
            allocation.parser_input_status,
            Some(FeralScriptParserInputConstructionStatus::RegistryLookupNotReady)
        );
        assert!(allocation.allocations.is_empty());
    }

    #[test]
    fn script_command_invocation_memory_reservation_plan_maps_runtime_allocator_helper() {
        let object_abi = ready_script_command_object_factory_abi_for_tests();
        let allocation = ready_script_command_invocation_allocation_plan_for_tests();
        let slide = 0x2222_0000_i64;

        let reservation =
            FeralScriptCommandInvocationMemoryReservationPlan::from_object_factory_abi(
                &object_abi,
                slide,
                allocation.total_allocation_bytes,
            );

        assert_eq!(
            reservation.status,
            FeralScriptCommandInvocationMemoryReservationStatus::ReadyForGuardedAllocationHelperCall
        );
        assert_eq!(reservation.command_name, "set_event_counter");
        assert_eq!(reservation.image_vmaddr_slide, slide);
        assert_eq!(
            reservation.static_allocation_helper_vmaddr,
            Some(0x101a_4c4d9)
        );
        assert_eq!(
            reservation.runtime_allocation_helper_vmaddr,
            Some(0x101a_4c4d9 + slide as u64)
        );
        assert_eq!(reservation.allocation_size_bytes, Some(0xa0));
    }

    #[test]
    fn script_command_invocation_memory_reservation_executor_feeds_allocation_manifest() {
        let object_abi = ready_script_command_object_factory_abi_for_tests();
        let sizing_allocation = ready_script_command_invocation_allocation_plan_for_tests();
        let reservation =
            FeralScriptCommandInvocationMemoryReservationPlan::from_object_factory_abi(
                &object_abi,
                0,
                sizing_allocation.total_allocation_bytes,
            );
        let observed = std::cell::RefCell::new(None::<(u64, usize)>);

        let report = feral_execute_script_command_invocation_memory_reservation_plan(
            &reservation,
            |allocator_vmaddr, allocation_size| {
                observed.replace(Some((allocator_vmaddr, allocation_size)));
                Some(0x7100_0000)
            },
        )
        .expect("ready reservation plan should call allocator through injected closure");

        assert_eq!(
            *observed.borrow(),
            Some((
                0x101a_4c4d9,
                sizing_allocation.total_allocation_bytes.unwrap()
            ))
        );
        assert_eq!(
            report.status,
            FeralScriptCommandInvocationMemoryReservationReportStatus::ReservedBaseAddress
        );
        assert_eq!(report.allocation_base_vmaddr, 0x7100_0000);

        let allocation = report.allocation_plan_from_components(
            &ready_script_command_call_plan_for_tests(0),
            &ready_script_parser_input_abi_for_tests(),
            &ready_script_parser_unicode_string_abi_for_tests(),
            &ready_script_command_registry_lookup_for_tests(0),
        );

        assert_eq!(
            allocation.status,
            FeralScriptCommandInvocationAllocationStatus::ReadyForGuardedInvocationAllocation
        );
        assert_eq!(allocation.allocation_base_vmaddr, Some(0x7100_0000));
        assert_eq!(
            allocation.total_allocation_bytes,
            sizing_allocation.total_allocation_bytes
        );
    }

    #[test]
    fn script_command_invocation_memory_reservation_requires_allocator_helper() {
        let mut object_abi = ready_script_command_object_factory_abi_for_tests();
        object_abi.allocation_helper_vmaddr = None;

        let reservation =
            FeralScriptCommandInvocationMemoryReservationPlan::from_object_factory_abi(
                &object_abi,
                0,
                Some(0xa0),
            );

        assert_eq!(
            reservation.status,
            FeralScriptCommandInvocationMemoryReservationStatus::MissingAllocationHelper
        );
        assert_eq!(reservation.runtime_allocation_helper_vmaddr, None);
    }

    #[test]
    fn script_command_invocation_memory_reservation_executor_rejects_null_allocator_return() {
        let object_abi = ready_script_command_object_factory_abi_for_tests();
        let reservation =
            FeralScriptCommandInvocationMemoryReservationPlan::from_object_factory_abi(
                &object_abi,
                0,
                Some(0xa0),
            );

        let error = feral_execute_script_command_invocation_memory_reservation_plan(
            &reservation,
            |_, _| None,
        )
        .expect_err("null allocator return should not become a usable allocation base");

        assert_eq!(
            error,
            FeralScriptCommandInvocationMemoryReservationError::AllocatorReturnedNull {
                allocator_vmaddr: 0x101a_4c4d9,
                allocation_size_bytes: 0xa0,
            }
        );
    }

    #[test]
    fn script_command_invocation_allocation_executor_copies_and_verifies_disposable_memory() {
        let allocation = ready_script_command_invocation_allocation_plan_for_tests();
        let memory = std::cell::RefCell::new(BTreeMap::<u64, Vec<u8>>::new());
        let write_order = std::cell::RefCell::new(Vec::new());

        let report = feral_execute_script_command_invocation_allocation_plan(
            &allocation,
            |runtime_vmaddr, bytes| {
                write_order.borrow_mut().push(runtime_vmaddr);
                memory.borrow_mut().insert(runtime_vmaddr, bytes.to_vec());
                true
            },
            |runtime_vmaddr, len| {
                memory
                    .borrow()
                    .get(&runtime_vmaddr)
                    .and_then(|bytes| bytes.get(..len).map(ToOwned::to_owned))
            },
        )
        .expect("ready allocation manifest should copy through injected closures");

        assert_eq!(
            report.status,
            FeralScriptCommandInvocationAllocationReportStatus::CopiedAndVerified
        );
        assert_eq!(report.allocations_written, allocation.allocations.len());
        assert_eq!(
            report.total_written_bytes,
            allocation
                .allocations
                .iter()
                .map(|chunk| chunk.bytes.len())
                .sum::<usize>()
        );
        assert_eq!(report.parser_input_vmaddr, allocation.parser_input_vmaddr);
        assert_eq!(
            report.handler_factory_vmaddr,
            allocation.handler_factory_vmaddr
        );
        assert_eq!(
            *write_order.borrow(),
            allocation
                .allocations
                .iter()
                .map(|chunk| chunk.runtime_vmaddr)
                .collect::<Vec<_>>()
        );
        for chunk in &allocation.allocations {
            assert_eq!(
                memory.borrow().get(&chunk.runtime_vmaddr),
                Some(&chunk.bytes)
            );
        }
    }

    #[test]
    fn script_command_invocation_allocation_executor_rejects_not_ready_without_writes() {
        let allocation = FeralScriptCommandInvocationAllocationPlan::from_components(
            &ready_script_command_call_plan_for_tests(0),
            &ready_script_parser_input_abi_for_tests(),
            &ready_script_parser_unicode_string_abi_for_tests(),
            &ready_script_command_registry_lookup_for_tests(0),
            None,
        );

        let error = feral_execute_script_command_invocation_allocation_plan(
            &allocation,
            |_, _| panic!("not-ready allocation plans must not write memory"),
            |_, _| panic!("not-ready allocation plans must not read memory"),
        )
        .expect_err("not-ready allocation manifest should be rejected");

        assert_eq!(
            error,
            FeralScriptCommandInvocationAllocationError::PlanNotReady {
                status: FeralScriptCommandInvocationAllocationStatus::MissingAllocationBaseAddress
            }
        );
    }

    #[test]
    fn script_command_invocation_allocation_executor_detects_verify_mismatch() {
        let allocation = ready_script_command_invocation_allocation_plan_for_tests();
        let first = allocation
            .allocations
            .first()
            .expect("ready allocation should include a text buffer");

        let error = feral_execute_script_command_invocation_allocation_plan(
            &allocation,
            |_, _| true,
            |runtime_vmaddr, len| {
                if runtime_vmaddr == first.runtime_vmaddr {
                    Some(vec![0; len])
                } else {
                    None
                }
            },
        )
        .expect_err("verification mismatch should be reported before handler calls");

        assert_eq!(
            error,
            FeralScriptCommandInvocationAllocationError::VerifyFailed {
                kind: FeralScriptCommandInvocationAllocationKind::TextBuffer,
                runtime_vmaddr: first.runtime_vmaddr,
                expected_bytes: first.bytes.clone(),
                observed_bytes: vec![0; first.bytes.len()],
            }
        );
    }

    #[test]
    fn script_command_object_factory_invocation_plan_uses_verified_allocation_report() {
        let allocation = ready_script_command_invocation_allocation_plan_for_tests();
        let allocation_report =
            ready_script_command_invocation_allocation_report_for_tests(&allocation);

        let factory_plan = FeralScriptCommandObjectFactoryInvocationPlan::from_verified_allocation(
            &allocation,
            &allocation_report,
        );

        assert_eq!(
            factory_plan.status,
            FeralScriptCommandObjectFactoryInvocationStatus::ReadyForGuardedObjectFactoryCall
        );
        assert_eq!(factory_plan.command_name, "set_event_counter");
        assert_eq!(
            factory_plan.parser_input_vmaddr,
            allocation.parser_input_vmaddr
        );
        assert_eq!(
            factory_plan.handler_factory_vmaddr,
            allocation.handler_factory_vmaddr
        );

        let observed = std::cell::RefCell::new(None::<(u64, u64)>);
        let report = feral_execute_script_command_object_factory_invocation_plan(
            &factory_plan,
            |handler_factory_vmaddr, parser_input_vmaddr| {
                observed.replace(Some((handler_factory_vmaddr, parser_input_vmaddr)));
                Some(0x7300_0000)
            },
        )
        .expect("ready factory plan should call through injected closure");

        assert_eq!(
            *observed.borrow(),
            Some((
                allocation.handler_factory_vmaddr.unwrap(),
                allocation.parser_input_vmaddr.unwrap(),
            ))
        );
        assert_eq!(
            report.status,
            FeralScriptCommandObjectFactoryInvocationReportStatus::ObjectCreated
        );
        assert_eq!(report.object_vmaddr, Some(0x7300_0000));
    }

    #[test]
    fn script_command_object_factory_invocation_plan_rejects_mismatched_allocation_report() {
        let allocation = ready_script_command_invocation_allocation_plan_for_tests();
        let mut allocation_report =
            ready_script_command_invocation_allocation_report_for_tests(&allocation);
        allocation_report.parser_input_vmaddr = Some(0xdead_beef);

        let factory_plan = FeralScriptCommandObjectFactoryInvocationPlan::from_verified_allocation(
            &allocation,
            &allocation_report,
        );

        assert_eq!(
            factory_plan.status,
            FeralScriptCommandObjectFactoryInvocationStatus::AllocationReportMismatch
        );
        assert_eq!(factory_plan.parser_input_vmaddr, Some(0xdead_beef));
        assert!(factory_plan.object_vmaddr.is_none());
    }

    #[test]
    fn script_command_object_factory_executor_preserves_null_factory_return() {
        let allocation = ready_script_command_invocation_allocation_plan_for_tests();
        let allocation_report =
            ready_script_command_invocation_allocation_report_for_tests(&allocation);
        let factory_plan = FeralScriptCommandObjectFactoryInvocationPlan::from_verified_allocation(
            &allocation,
            &allocation_report,
        );

        let report =
            feral_execute_script_command_object_factory_invocation_plan(&factory_plan, |_, _| None)
                .expect("upstream factory null return is a reportable no-object outcome");

        assert_eq!(
            report.status,
            FeralScriptCommandObjectFactoryInvocationReportStatus::FactoryReturnedNull
        );
        assert_eq!(report.object_vmaddr, None);
    }

    #[test]
    fn script_command_object_method_invocation_plan_uses_created_object_report() {
        let factory_plan = ready_script_command_object_factory_invocation_plan_for_tests();
        let factory_report =
            ready_script_command_object_factory_invocation_report_for_tests(&factory_plan);

        let method_plan = FeralScriptCommandObjectMethodInvocationPlan::from_factory_report(
            &factory_plan,
            &factory_report,
        );

        assert_eq!(
            method_plan.status,
            FeralScriptCommandObjectMethodInvocationStatus::ReadyForGuardedObjectMethodCall
        );
        assert_eq!(method_plan.command_name, "set_event_counter");
        assert_eq!(method_plan.object_vmaddr, Some(0x7300_0000));

        let observed = std::cell::RefCell::new(None::<u64>);
        let report = feral_execute_script_command_object_method_invocation_plan(
            &method_plan,
            |object_vmaddr| {
                observed.replace(Some(object_vmaddr));
                true
            },
        )
        .expect("ready method plan should call through injected closure");

        assert_eq!(*observed.borrow(), Some(0x7300_0000));
        assert_eq!(
            report.status,
            FeralScriptCommandObjectMethodInvocationReportStatus::NativeMethodInvoked
        );
        assert_eq!(report.object_vmaddr, 0x7300_0000);
    }

    #[test]
    fn script_command_object_method_invocation_plan_rejects_null_factory_report() {
        let factory_plan = ready_script_command_object_factory_invocation_plan_for_tests();
        let factory_report = FeralScriptCommandObjectFactoryInvocationReport {
            status: FeralScriptCommandObjectFactoryInvocationReportStatus::FactoryReturnedNull,
            command_name: factory_plan.command_name.clone(),
            parser_input_vmaddr: factory_plan.parser_input_vmaddr.unwrap(),
            handler_factory_vmaddr: factory_plan.handler_factory_vmaddr.unwrap(),
            object_vmaddr: None,
        };

        let method_plan = FeralScriptCommandObjectMethodInvocationPlan::from_factory_report(
            &factory_plan,
            &factory_report,
        );

        assert_eq!(
            method_plan.status,
            FeralScriptCommandObjectMethodInvocationStatus::FactoryReportNoObject
        );
        assert_eq!(method_plan.object_vmaddr, None);
    }

    #[test]
    fn script_command_object_method_executor_preserves_false_native_result() {
        let factory_plan = ready_script_command_object_factory_invocation_plan_for_tests();
        let factory_report =
            ready_script_command_object_factory_invocation_report_for_tests(&factory_plan);
        let method_plan = FeralScriptCommandObjectMethodInvocationPlan::from_factory_report(
            &factory_plan,
            &factory_report,
        );

        let report =
            feral_execute_script_command_object_method_invocation_plan(&method_plan, |_| false)
                .expect("method closure false is report evidence, not a Lua-visible return");

        assert_eq!(
            report.status,
            FeralScriptCommandObjectMethodInvocationReportStatus::NativeMethodReturnedFalse
        );
    }

    #[test]
    fn script_command_native_allocator_adapter_calls_disposable_extern_function() {
        let _guard = CALL_THROUGH_STATE_TEST_LOCK.lock().unwrap();
        TEST_SCRIPT_ALLOCATOR_SIZE.store(0, Ordering::Relaxed);
        TEST_SCRIPT_ALLOCATOR_RETURN.store(0x7100_0000, Ordering::Relaxed);

        let allocation = unsafe {
            feral_call_script_command_allocation_helper(
                test_script_command_allocator as *const () as usize as u64,
                0xa0,
            )
        }
        .expect("disposable allocator function should be callable");

        assert_eq!(allocation, Some(0x7100_0000));
        assert_eq!(TEST_SCRIPT_ALLOCATOR_SIZE.load(Ordering::Relaxed), 0xa0);
    }

    #[test]
    fn script_command_native_object_factory_adapter_preserves_null_return() {
        let _guard = CALL_THROUGH_STATE_TEST_LOCK.lock().unwrap();
        TEST_SCRIPT_FACTORY_PARSER.store(0, Ordering::Relaxed);
        TEST_SCRIPT_FACTORY_RETURN.store(0, Ordering::Relaxed);

        let object = unsafe {
            feral_call_script_command_object_factory(
                test_script_command_object_factory as *const () as usize as u64,
                0x7200_0088,
            )
        }
        .expect("disposable factory function should be callable");

        assert_eq!(object, None);
        assert_eq!(
            TEST_SCRIPT_FACTORY_PARSER.load(Ordering::Relaxed),
            0x7200_0088
        );
    }

    #[test]
    fn script_command_native_object_method_adapter_reads_vtable_and_calls_first_entry() {
        let _guard = CALL_THROUGH_STATE_TEST_LOCK.lock().unwrap();
        TEST_SCRIPT_METHOD_OBJECT.store(0, Ordering::Relaxed);
        let object_vmaddr = 0x7300_0000_u64;
        let vtable_vmaddr = 0x7400_0000_u64;
        let method_vmaddr = test_script_command_object_method as *const () as usize as u64;
        let memory = BTreeMap::from([
            (object_vmaddr, vtable_vmaddr.to_le_bytes().to_vec()),
            (vtable_vmaddr, method_vmaddr.to_le_bytes().to_vec()),
        ]);

        unsafe {
            feral_call_script_command_object_method_vtable_entry(object_vmaddr, |vmaddr, len| {
                read_mock_live_memory(&memory, vmaddr, len)
            })
        }
        .expect("disposable object method should be callable through vtable bytes");

        assert_eq!(
            TEST_SCRIPT_METHOD_OBJECT.load(Ordering::Relaxed),
            object_vmaddr as usize
        );
    }

    #[test]
    fn script_command_native_object_method_adapter_rejects_missing_vtable_bytes() {
        let error = unsafe {
            feral_call_script_command_object_method_vtable_entry(0x7300_0000, |_, _| None)
        }
        .expect_err("missing object bytes should stop before method call");

        assert_eq!(
            error,
            FeralScriptCommandNativeCallError::MissingObjectVtableBytes {
                object_vmaddr: 0x7300_0000,
            }
        );
    }

    #[test]
    fn script_command_guarded_invocation_pipeline_runs_all_closure_stages() {
        let allocation = ready_script_command_invocation_allocation_plan_for_tests();
        let memory = std::cell::RefCell::new(BTreeMap::<u64, Vec<u8>>::new());
        let factory_observed = std::cell::RefCell::new(None::<(u64, u64)>);
        let method_observed = std::cell::RefCell::new(None::<u64>);

        let report = feral_execute_script_command_guarded_invocation(
            &allocation,
            |runtime_vmaddr, bytes| {
                memory.borrow_mut().insert(runtime_vmaddr, bytes.to_vec());
                true
            },
            |runtime_vmaddr, len| {
                memory
                    .borrow()
                    .get(&runtime_vmaddr)
                    .and_then(|bytes| bytes.get(..len).map(ToOwned::to_owned))
            },
            |handler_factory_vmaddr, parser_input_vmaddr| {
                factory_observed.replace(Some((handler_factory_vmaddr, parser_input_vmaddr)));
                Some(0x7300_0000)
            },
            |object_vmaddr| {
                method_observed.replace(Some(object_vmaddr));
                true
            },
        )
        .expect("ready guarded invocation should run through injected closures");

        assert_eq!(
            report.status,
            FeralScriptCommandGuardedInvocationReportStatus::ObjectMethodInvoked
        );
        assert_eq!(report.command_name, "set_event_counter");
        assert_eq!(report.object_vmaddr, Some(0x7300_0000));
        assert_eq!(
            *factory_observed.borrow(),
            Some((
                allocation.handler_factory_vmaddr.unwrap(),
                allocation.parser_input_vmaddr.unwrap()
            ))
        );
        assert_eq!(*method_observed.borrow(), Some(0x7300_0000));
    }

    #[test]
    fn script_command_guarded_invocation_pipeline_stops_before_factory_on_allocation_error() {
        let allocation = ready_script_command_invocation_allocation_plan_for_tests();
        let first = allocation.allocations.first().unwrap();

        let error = feral_execute_script_command_guarded_invocation(
            &allocation,
            |_, _| true,
            |runtime_vmaddr, len| {
                if runtime_vmaddr == first.runtime_vmaddr {
                    Some(vec![0; len])
                } else {
                    None
                }
            },
            |_, _| panic!("allocation failure must stop before factory call"),
            |_| panic!("allocation failure must stop before method call"),
        )
        .expect_err("allocation verify failure should stop the pipeline");

        assert_eq!(
            error,
            FeralScriptCommandGuardedInvocationError::Allocation(
                FeralScriptCommandInvocationAllocationError::VerifyFailed {
                    kind: FeralScriptCommandInvocationAllocationKind::TextBuffer,
                    runtime_vmaddr: first.runtime_vmaddr,
                    expected_bytes: first.bytes.clone(),
                    observed_bytes: vec![0; first.bytes.len()],
                }
            )
        );
    }

    #[test]
    fn script_command_guarded_invocation_pipeline_preserves_factory_null_return() {
        let allocation = ready_script_command_invocation_allocation_plan_for_tests();
        let memory = std::cell::RefCell::new(BTreeMap::<u64, Vec<u8>>::new());

        let report = feral_execute_script_command_guarded_invocation(
            &allocation,
            |runtime_vmaddr, bytes| {
                memory.borrow_mut().insert(runtime_vmaddr, bytes.to_vec());
                true
            },
            |runtime_vmaddr, len| {
                memory
                    .borrow()
                    .get(&runtime_vmaddr)
                    .and_then(|bytes| bytes.get(..len).map(ToOwned::to_owned))
            },
            |_, _| None,
            |_| panic!("null factory return must not call the object method"),
        )
        .expect("factory null is an upstream return path, not an executor error");

        assert_eq!(
            report.status,
            FeralScriptCommandGuardedInvocationReportStatus::FactoryReturnedNull
        );
        assert_eq!(report.object_vmaddr, None);
    }

    #[test]
    fn script_command_reserved_guarded_invocation_pipeline_reserves_then_runs_all_stages() {
        let reservation = ready_script_command_invocation_memory_reservation_plan_for_tests();
        let call_plan = ready_script_command_call_plan_for_tests(0);
        let parser_abi = ready_script_parser_input_abi_for_tests();
        let string_abi = ready_script_parser_unicode_string_abi_for_tests();
        let registry_lookup = ready_script_command_registry_lookup_for_tests(0);
        let sizing_allocation = ready_script_command_invocation_allocation_plan_for_tests();
        let memory = std::cell::RefCell::new(BTreeMap::<u64, Vec<u8>>::new());
        let observed_reservation = std::cell::RefCell::new(None::<(u64, usize)>);
        let factory_observed = std::cell::RefCell::new(None::<(u64, u64)>);
        let method_observed = std::cell::RefCell::new(None::<u64>);

        let report = feral_execute_script_command_reserved_guarded_invocation(
            FeralScriptCommandReservedGuardedInvocationPlan {
                reservation_plan: &reservation,
                call_plan: &call_plan,
                parser_abi: &parser_abi,
                string_abi: &string_abi,
                registry_lookup: &registry_lookup,
            },
            |allocator_vmaddr, allocation_size| {
                observed_reservation.replace(Some((allocator_vmaddr, allocation_size)));
                Some(0x7100_0000)
            },
            |runtime_vmaddr, bytes| {
                memory.borrow_mut().insert(runtime_vmaddr, bytes.to_vec());
                true
            },
            |runtime_vmaddr, len| {
                memory
                    .borrow()
                    .get(&runtime_vmaddr)
                    .and_then(|bytes| bytes.get(..len).map(ToOwned::to_owned))
            },
            |handler_factory_vmaddr, parser_input_vmaddr| {
                factory_observed.replace(Some((handler_factory_vmaddr, parser_input_vmaddr)));
                Some(0x7300_0000)
            },
            |object_vmaddr| {
                method_observed.replace(Some(object_vmaddr));
                true
            },
        )
        .expect("reserved guarded invocation should run through injected native seams");

        assert_eq!(
            *observed_reservation.borrow(),
            Some((
                0x101a_4c4d9,
                sizing_allocation.total_allocation_bytes.unwrap()
            ))
        );
        assert_eq!(
            report.status,
            FeralScriptCommandGuardedInvocationReportStatus::ObjectMethodInvoked
        );
        assert_eq!(report.command_name, "set_event_counter");
        assert_eq!(
            report.allocations_written,
            sizing_allocation.allocations.len()
        );
        assert_eq!(report.object_vmaddr, Some(0x7300_0000));
        assert_eq!(
            *factory_observed.borrow(),
            Some((
                sizing_allocation.handler_factory_vmaddr.unwrap(),
                sizing_allocation.parser_input_vmaddr.unwrap()
            ))
        );
        assert_eq!(*method_observed.borrow(), Some(0x7300_0000));
    }

    #[test]
    fn script_command_reserved_guarded_invocation_stops_before_writes_on_allocator_null() {
        let reservation = ready_script_command_invocation_memory_reservation_plan_for_tests();
        let call_plan = ready_script_command_call_plan_for_tests(0);
        let parser_abi = ready_script_parser_input_abi_for_tests();
        let string_abi = ready_script_parser_unicode_string_abi_for_tests();
        let registry_lookup = ready_script_command_registry_lookup_for_tests(0);

        let error = feral_execute_script_command_reserved_guarded_invocation(
            FeralScriptCommandReservedGuardedInvocationPlan {
                reservation_plan: &reservation,
                call_plan: &call_plan,
                parser_abi: &parser_abi,
                string_abi: &string_abi,
                registry_lookup: &registry_lookup,
            },
            |_, _| None,
            |_, _| panic!("allocator failure must stop before memory writes"),
            |_, _| panic!("allocator failure must stop before memory reads"),
            |_, _| panic!("allocator failure must stop before factory call"),
            |_| panic!("allocator failure must stop before object method call"),
        )
        .expect_err("allocator null must remain an explicit reservation error");

        assert_eq!(
            error,
            FeralScriptCommandGuardedInvocationError::Reservation(
                FeralScriptCommandInvocationMemoryReservationError::AllocatorReturnedNull {
                    allocator_vmaddr: 0x101a_4c4d9,
                    allocation_size_bytes: 0xa0,
                }
            )
        );
    }

    #[test]
    fn script_command_reserved_guarded_invocation_can_use_native_call_adapters() {
        let _guard = CALL_THROUGH_STATE_TEST_LOCK.lock().unwrap();
        TEST_SCRIPT_ALLOCATOR_SIZE.store(0, Ordering::Relaxed);
        TEST_SCRIPT_ALLOCATOR_RETURN.store(0x7100_0000, Ordering::Relaxed);
        TEST_SCRIPT_FACTORY_PARSER.store(0, Ordering::Relaxed);
        TEST_SCRIPT_FACTORY_RETURN.store(0x7300_0000, Ordering::Relaxed);
        TEST_SCRIPT_METHOD_OBJECT.store(0, Ordering::Relaxed);

        let call_plan = ready_script_command_call_plan_for_tests(0);
        let parser_abi = ready_script_parser_input_abi_for_tests();
        let string_abi = ready_script_parser_unicode_string_abi_for_tests();
        let mut registry_lookup = ready_script_command_registry_lookup_for_tests(0);
        let factory_vmaddr = test_script_command_object_factory as *const () as usize as u64;
        registry_lookup.observed_handler_factory_vmaddr = Some(factory_vmaddr);
        registry_lookup.expected_handler_factory_vmaddr = Some(factory_vmaddr);
        let sizing_allocation = FeralScriptCommandInvocationAllocationPlan::from_components(
            &call_plan,
            &parser_abi,
            &string_abi,
            &registry_lookup,
            Some(0x7100_0000),
        );
        let mut object_abi = ready_script_command_object_factory_abi_for_tests();
        object_abi.allocation_helper_vmaddr =
            Some(test_script_command_allocator as *const () as usize as u64);
        let reservation =
            FeralScriptCommandInvocationMemoryReservationPlan::from_object_factory_abi(
                &object_abi,
                0,
                sizing_allocation.total_allocation_bytes,
            );
        let object_vmaddr = 0x7300_0000_u64;
        let vtable_vmaddr = 0x7400_0000_u64;
        let method_vmaddr = test_script_command_object_method as *const () as usize as u64;
        let memory = std::cell::RefCell::new(BTreeMap::from([
            (object_vmaddr, vtable_vmaddr.to_le_bytes().to_vec()),
            (vtable_vmaddr, method_vmaddr.to_le_bytes().to_vec()),
        ]));

        let report = feral_execute_script_command_reserved_guarded_invocation(
            FeralScriptCommandReservedGuardedInvocationPlan {
                reservation_plan: &reservation,
                call_plan: &call_plan,
                parser_abi: &parser_abi,
                string_abi: &string_abi,
                registry_lookup: &registry_lookup,
            },
            |allocator_vmaddr, allocation_size| unsafe {
                feral_call_script_command_allocation_helper(allocator_vmaddr, allocation_size)
                    .expect("disposable allocator adapter should not fail")
            },
            |runtime_vmaddr, bytes| {
                memory.borrow_mut().insert(runtime_vmaddr, bytes.to_vec());
                true
            },
            |runtime_vmaddr, len| read_mock_live_memory(&memory.borrow(), runtime_vmaddr, len),
            |handler_factory_vmaddr, parser_input_vmaddr| unsafe {
                feral_call_script_command_object_factory(
                    handler_factory_vmaddr,
                    parser_input_vmaddr,
                )
                .expect("disposable object factory adapter should not fail")
            },
            |object_vmaddr| unsafe {
                feral_call_script_command_object_method_vtable_entry(
                    object_vmaddr,
                    |vmaddr, len| read_mock_live_memory(&memory.borrow(), vmaddr, len),
                )
                .is_ok()
            },
        )
        .expect("native adapters should drive the reserved pipeline in disposable memory");

        assert_eq!(
            report.status,
            FeralScriptCommandGuardedInvocationReportStatus::ObjectMethodInvoked
        );
        assert_eq!(report.object_vmaddr, Some(object_vmaddr));
        assert_eq!(TEST_SCRIPT_ALLOCATOR_SIZE.load(Ordering::Relaxed), 0xa0);
        assert_eq!(
            TEST_SCRIPT_FACTORY_PARSER.load(Ordering::Relaxed),
            sizing_allocation.parser_input_vmaddr.unwrap() as usize
        );
        assert_eq!(
            TEST_SCRIPT_METHOD_OBJECT.load(Ordering::Relaxed),
            object_vmaddr as usize
        );
    }

    #[test]
    fn script_command_current_process_readiness_gate_reaches_ready_without_registration_context() {
        let live_registry = 0x7000_1000_u64;
        let entries = 0x7000_2000_u64;
        let target_name = 0x7000_3000_u64;
        let expected_class_pointer = 0x101c_7e19c_u64;
        let mut memory = script_registry_memory_for_tests(
            live_registry,
            entries,
            &[(target_name, expected_class_pointer, 0x1001_0d670)],
            &[(target_name, "set_event_counter")],
        );
        memory.insert(0x103a_230a8, live_registry.to_le_bytes().to_vec());

        let readiness = FeralScriptCommandCurrentProcessReadinessPlan::from_components(
            &ready_script_command_object_factory_abi_for_tests(),
            &ready_script_command_call_plan_for_tests(0),
            &ready_script_parser_input_abi_for_tests(),
            &ready_script_parser_unicode_string_abi_for_tests(),
            &ready_script_command_registry_abi_for_tests(),
            0,
            |vmaddr, len| read_mock_live_memory(&memory, vmaddr, len),
        );

        assert_eq!(
            readiness.status,
            FeralScriptCommandCurrentProcessReadinessStatus::ReadyForCurrentProcessGuardedInvocation
        );
        assert!(readiness.is_ready_for_current_process_executor());
        assert_eq!(readiness.command_name, "set_event_counter");
        assert_eq!(readiness.full_command, "set_event_counter CounterName 25");
        assert_eq!(readiness.live_registry_vmaddr, Some(live_registry));
        assert_eq!(readiness.runtime_script_class_vmaddr, Some(entries + 0x8));
        assert_eq!(readiness.class_pointer_vmaddr, Some(expected_class_pointer));
        assert_eq!(readiness.handler_factory_vmaddr, Some(0x1001_0d670));
        assert_eq!(
            readiness.runtime_allocation_helper_vmaddr,
            Some(0x101a_4c4d9)
        );
        assert_eq!(readiness.allocation_size_bytes, Some(0xa0));
        assert_eq!(
            readiness.reservation_status,
            Some(
                FeralScriptCommandInvocationMemoryReservationStatus::ReadyForGuardedAllocationHelperCall
            )
        );
        assert_eq!(
            readiness.sizing_allocation_status,
            Some(FeralScriptCommandInvocationAllocationStatus::ReadyForGuardedInvocationAllocation)
        );
    }

    #[test]
    fn script_command_current_process_readiness_builds_from_probe_route_and_live_registry() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_macho_with_script_handler_body();
        let slide = 0x2222_0000_i64;
        let live_registry = 0x7000_1000_u64;
        let entries = 0x7000_2000_u64;
        let target_name = 0x7000_3000_u64;
        let expected_class_pointer = 0x101c_7e19c + slide as u64;
        let mut memory = script_registry_memory_for_tests(
            live_registry,
            entries,
            &[(
                target_name,
                expected_class_pointer,
                0x1001_0d670 + slide as u64,
            )],
            &[(target_name, "set_event_counter")],
        );
        insert_registration_context_class_pointer_for_tests(
            &mut memory,
            slide,
            expected_class_pointer,
        );
        memory.insert(
            0x103a_230a8 + slide as u64,
            live_registry.to_le_bytes().to_vec(),
        );
        let runtime_data_plan = probe.feral_runtime_catalog_data_seam_plan_with_reader(
            &bytes,
            slide,
            |_vmaddr, len| Some(vec![0x42; len]),
        );

        let readiness = probe.feral_script_command_current_process_readiness_plan_with_reader(
            &bytes,
            &runtime_data_plan,
            "M2TWEOP.setScriptCounter",
            "CounterName",
            "CounterName 25",
            |vmaddr, len| read_mock_live_memory(&memory, vmaddr, len),
        );

        assert_eq!(
            readiness.status,
            FeralScriptCommandCurrentProcessReadinessStatus::ReadyForCurrentProcessGuardedInvocation
        );
        assert_eq!(readiness.command_name, "set_event_counter");
        assert_eq!(readiness.full_command, "set_event_counter CounterName 25");
        assert_eq!(readiness.live_registry_vmaddr, Some(live_registry));
        assert_eq!(readiness.runtime_script_class_vmaddr, Some(entries + 0x8));
        assert_eq!(readiness.class_pointer_vmaddr, Some(expected_class_pointer));
        assert_eq!(
            readiness.handler_factory_vmaddr,
            Some(0x1001_0d670 + slide as u64)
        );
        assert_eq!(
            readiness.runtime_allocation_helper_vmaddr,
            Some(0x101a_4c4d9 + slide as u64)
        );
        assert_eq!(readiness.allocation_size_bytes, Some(0xa0));
    }

    #[test]
    fn script_command_current_process_invocation_plan_builds_reusable_reserved_plan_from_probe_route(
    ) {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_macho_with_script_handler_body();
        let slide = 0x2222_0000_i64;
        let live_registry = 0x7000_1000_u64;
        let entries = 0x7000_2000_u64;
        let target_name = 0x7000_3000_u64;
        let expected_class_pointer = 0x101c_7e19c + slide as u64;
        let mut memory = script_registry_memory_for_tests(
            live_registry,
            entries,
            &[(
                target_name,
                expected_class_pointer,
                0x1001_0d670 + slide as u64,
            )],
            &[(target_name, "set_event_counter")],
        );
        memory.insert(
            0x103a_230a8 + slide as u64,
            live_registry.to_le_bytes().to_vec(),
        );
        let runtime_data_plan = probe.feral_runtime_catalog_data_seam_plan_with_reader(
            &bytes,
            slide,
            |_vmaddr, len| Some(vec![0x42; len]),
        );

        let invocation_plan = probe
            .feral_script_command_current_process_invocation_plan_with_reader(
                &bytes,
                &runtime_data_plan,
                "M2TWEOP.setScriptCounter",
                "CounterName",
                "CounterName 25",
                |vmaddr, len| read_mock_live_memory(&memory, vmaddr, len),
            );

        assert_eq!(
            invocation_plan.readiness.status,
            FeralScriptCommandCurrentProcessReadinessStatus::ReadyForCurrentProcessGuardedInvocation
        );
        assert_eq!(invocation_plan.call_plan.command_name, "set_event_counter");
        assert_eq!(
            invocation_plan.call_plan.full_command,
            "set_event_counter CounterName 25"
        );
        assert_eq!(
            invocation_plan
                .sizing_allocation
                .as_ref()
                .map(|plan| plan.status),
            Some(FeralScriptCommandInvocationAllocationStatus::ReadyForGuardedInvocationAllocation)
        );
        let reserved_plan = invocation_plan
            .reserved_guarded_invocation_plan()
            .expect("ready invocation plan should produce a reusable reserved plan");
        assert!(invocation_plan
            .readiness
            .matches_reserved_invocation_plan(&reserved_plan));
    }

    #[test]
    fn script_command_current_process_invocation_plan_rejects_missing_live_registry_without_reserved_plan(
    ) {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_macho_with_script_handler_body();
        let runtime_data_plan =
            probe.feral_runtime_catalog_data_seam_plan_with_reader(&bytes, 0, |_vmaddr, len| {
                Some(vec![0x42; len])
            });

        let invocation_plan = probe
            .feral_script_command_current_process_invocation_plan_with_reader(
                &bytes,
                &runtime_data_plan,
                "M2TWEOP.setScriptCounter",
                "CounterName",
                "CounterName 25",
                |_vmaddr, _len| None,
            );

        assert!(!invocation_plan
            .readiness
            .is_ready_for_current_process_executor());
        assert_eq!(
            invocation_plan.readiness.status,
            FeralScriptCommandCurrentProcessReadinessStatus::RuntimeRegistryPlanNotReady
        );
        assert!(invocation_plan.reserved_guarded_invocation_plan().is_none());
    }

    #[test]
    fn script_command_current_process_readiness_gate_rejects_missing_live_registry_pointer() {
        let readiness = FeralScriptCommandCurrentProcessReadinessPlan::from_components(
            &ready_script_command_object_factory_abi_for_tests(),
            &ready_script_command_call_plan_for_tests(0),
            &ready_script_parser_input_abi_for_tests(),
            &ready_script_parser_unicode_string_abi_for_tests(),
            &ready_script_command_registry_abi_for_tests(),
            0,
            |_vmaddr, _len| None,
        );

        assert_eq!(
            readiness.status,
            FeralScriptCommandCurrentProcessReadinessStatus::RuntimeRegistryPlanNotReady
        );
        assert!(!readiness.is_ready_for_current_process_executor());
        assert_eq!(
            readiness.runtime_registry_status,
            Some(FeralRuntimeScriptCommandRegistryStatus::MissingLiveGlobalRegistryPointerBytes)
        );
        assert_eq!(readiness.registry_lookup_status, None);
        assert_eq!(readiness.reservation_status, None);
        assert_eq!(readiness.sizing_allocation_status, None);
        assert_eq!(readiness.allocation_size_bytes, None);
    }

    #[test]
    fn script_command_readiness_poll_stops_when_later_attempt_becomes_ready() {
        let live_registry = 0x7000_1000_u64;
        let entries = 0x7000_2000_u64;
        let target_name = 0x7000_3000_u64;
        let expected_class_pointer = 0x101c_7e19c_u64;
        let mut memory = script_registry_memory_for_tests(
            live_registry,
            entries,
            &[(target_name, expected_class_pointer, 0x1001_0d670)],
            &[(target_name, "set_event_counter")],
        );
        memory.insert(0x103a_230a8, live_registry.to_le_bytes().to_vec());
        insert_registration_context_class_pointer_for_tests(&mut memory, 0, expected_class_pointer);
        let mut waited_after_attempts = Vec::new();

        let report = poll_feral_script_command_current_process_readiness(
            3,
            |attempt| {
                FeralScriptCommandCurrentProcessReadinessPlan::from_components(
                    &ready_script_command_object_factory_abi_for_tests(),
                    &ready_script_command_call_plan_for_tests(0),
                    &ready_script_parser_input_abi_for_tests(),
                    &ready_script_parser_unicode_string_abi_for_tests(),
                    &ready_script_command_registry_abi_for_tests(),
                    0,
                    |vmaddr, len| {
                        if attempt == 1 {
                            None
                        } else {
                            read_mock_live_memory(&memory, vmaddr, len)
                        }
                    },
                )
            },
            |attempt| waited_after_attempts.push(attempt),
        );

        assert_eq!(report.status, FeralScriptCommandReadinessPollStatus::Ready);
        assert!(report.is_ready());
        assert_eq!(report.requested_attempts, 3);
        assert_eq!(report.attempts.len(), 2);
        assert_eq!(waited_after_attempts, vec![1]);
        assert_eq!(
            report.attempts[0].readiness.status,
            FeralScriptCommandCurrentProcessReadinessStatus::RuntimeRegistryPlanNotReady
        );
        assert_eq!(
            report.final_readiness().unwrap().status,
            FeralScriptCommandCurrentProcessReadinessStatus::ReadyForCurrentProcessGuardedInvocation
        );

        let line =
            script_command_readiness_poll_marker_line(&report, Path::new("/tmp/Medieval II"));
        assert!(line.contains("hook_script_command_readiness_poll status=Ready"));
        assert!(line.contains("requested_attempts=3"));
        assert!(line.contains("observed_attempts=2"));
        assert!(line.contains("final_attempt=2"));
        assert!(line.contains("ready=true"));
        assert!(line.contains("final_status=ReadyForCurrentProcessGuardedInvocation"));
        assert!(line.contains("no_memory_patched=true"));
    }

    #[test]
    fn script_command_readiness_poll_times_out_without_native_calls() {
        let mut waited_after_attempts = Vec::new();

        let report = poll_feral_script_command_current_process_readiness(
            2,
            |_attempt| {
                FeralScriptCommandCurrentProcessReadinessPlan::from_components(
                    &ready_script_command_object_factory_abi_for_tests(),
                    &ready_script_command_call_plan_for_tests(0),
                    &ready_script_parser_input_abi_for_tests(),
                    &ready_script_parser_unicode_string_abi_for_tests(),
                    &ready_script_command_registry_abi_for_tests(),
                    0,
                    |_vmaddr, _len| None,
                )
            },
            |attempt| waited_after_attempts.push(attempt),
        );

        assert_eq!(
            report.status,
            FeralScriptCommandReadinessPollStatus::TimedOut
        );
        assert!(!report.is_ready());
        assert_eq!(report.requested_attempts, 2);
        assert_eq!(report.attempts.len(), 2);
        assert_eq!(waited_after_attempts, vec![1]);
        assert_eq!(
            report.final_readiness().unwrap().status,
            FeralScriptCommandCurrentProcessReadinessStatus::RuntimeRegistryPlanNotReady
        );

        let line =
            script_command_readiness_poll_marker_line(&report, Path::new("/tmp/Medieval II"));
        assert!(line.contains("hook_script_command_readiness_poll status=TimedOut"));
        assert!(line.contains("observed_attempts=2"));
        assert!(line.contains("ready=false"));
        assert!(line.contains("final_status=RuntimeRegistryPlanNotReady"));
        assert!(line.contains("no_memory_patched=true"));
    }

    #[test]
    fn current_process_executor_readiness_wrapper_rejects_not_ready_without_native_calls() {
        let _guard = CALL_THROUGH_STATE_TEST_LOCK.lock().unwrap();
        TEST_SCRIPT_ALLOCATOR_SIZE.store(0, Ordering::Relaxed);
        TEST_SCRIPT_ALLOCATOR_RETURN.store(0x7100_0000, Ordering::Relaxed);
        TEST_SCRIPT_FACTORY_PARSER.store(0, Ordering::Relaxed);
        TEST_SCRIPT_FACTORY_RETURN.store(0x7300_0000, Ordering::Relaxed);
        TEST_SCRIPT_METHOD_OBJECT.store(0, Ordering::Relaxed);

        let readiness = FeralScriptCommandCurrentProcessReadinessPlan::from_components(
            &ready_script_command_object_factory_abi_for_tests(),
            &ready_script_command_call_plan_for_tests(0),
            &ready_script_parser_input_abi_for_tests(),
            &ready_script_parser_unicode_string_abi_for_tests(),
            &ready_script_command_registry_abi_for_tests(),
            0,
            |_vmaddr, _len| None,
        );
        let mut object_abi = ready_script_command_object_factory_abi_for_tests();
        object_abi.allocation_helper_vmaddr =
            Some(test_script_command_allocator as *const () as usize as u64);
        let reservation =
            FeralScriptCommandInvocationMemoryReservationPlan::from_object_factory_abi(
                &object_abi,
                0,
                Some(0xa0),
            );
        let call_plan = ready_script_command_call_plan_for_tests(0);
        let parser_abi = ready_script_parser_input_abi_for_tests();
        let string_abi = ready_script_parser_unicode_string_abi_for_tests();
        let registry_lookup = ready_script_command_registry_lookup_for_tests(0);

        let error = unsafe {
            feral_execute_current_process_script_command_if_ready(
                &readiness,
                FeralScriptCommandReservedGuardedInvocationPlan {
                    reservation_plan: &reservation,
                    call_plan: &call_plan,
                    parser_abi: &parser_abi,
                    string_abi: &string_abi,
                    registry_lookup: &registry_lookup,
                },
            )
        }
        .expect_err("readiness wrapper must reject before native allocator/factory/method calls");

        assert_eq!(
            error,
            FeralScriptCommandCurrentProcessInvocationError::Readiness(
                FeralScriptCommandCurrentProcessReadinessStatus::RuntimeRegistryPlanNotReady
            )
        );
        assert_eq!(TEST_SCRIPT_ALLOCATOR_SIZE.load(Ordering::Relaxed), 0);
        assert_eq!(TEST_SCRIPT_FACTORY_PARSER.load(Ordering::Relaxed), 0);
        assert_eq!(TEST_SCRIPT_METHOD_OBJECT.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn current_process_executor_readiness_wrapper_rejects_mismatched_plan_without_native_calls() {
        let _guard = CALL_THROUGH_STATE_TEST_LOCK.lock().unwrap();
        TEST_SCRIPT_ALLOCATOR_SIZE.store(0, Ordering::Relaxed);
        TEST_SCRIPT_ALLOCATOR_RETURN.store(0x7100_0000, Ordering::Relaxed);
        TEST_SCRIPT_FACTORY_PARSER.store(0, Ordering::Relaxed);
        TEST_SCRIPT_FACTORY_RETURN.store(0x7300_0000, Ordering::Relaxed);
        TEST_SCRIPT_METHOD_OBJECT.store(0, Ordering::Relaxed);

        let live_registry = 0x7000_1000_u64;
        let entries = 0x7000_2000_u64;
        let target_name = 0x7000_3000_u64;
        let expected_class_pointer = 0x101c_7e19c_u64;
        let mut memory = script_registry_memory_for_tests(
            live_registry,
            entries,
            &[(target_name, expected_class_pointer, 0x1001_0d670)],
            &[(target_name, "set_event_counter")],
        );
        memory.insert(0x103a_230a8, live_registry.to_le_bytes().to_vec());
        insert_registration_context_class_pointer_for_tests(&mut memory, 0, expected_class_pointer);
        let readiness = FeralScriptCommandCurrentProcessReadinessPlan::from_components(
            &ready_script_command_object_factory_abi_for_tests(),
            &ready_script_command_call_plan_for_tests(0),
            &ready_script_parser_input_abi_for_tests(),
            &ready_script_parser_unicode_string_abi_for_tests(),
            &ready_script_command_registry_abi_for_tests(),
            0,
            |vmaddr, len| read_mock_live_memory(&memory, vmaddr, len),
        );
        let reservation = ready_script_command_invocation_memory_reservation_plan_for_tests();
        let mut mismatched_call_plan = ready_script_command_call_plan_for_tests(0);
        mismatched_call_plan.command_name = "other_script_command".to_owned();
        let parser_abi = ready_script_parser_input_abi_for_tests();
        let string_abi = ready_script_parser_unicode_string_abi_for_tests();
        let registry_lookup = ready_script_command_registry_lookup_for_tests(0);

        let error = unsafe {
            feral_execute_current_process_script_command_if_ready(
                &readiness,
                FeralScriptCommandReservedGuardedInvocationPlan {
                    reservation_plan: &reservation,
                    call_plan: &mismatched_call_plan,
                    parser_abi: &parser_abi,
                    string_abi: &string_abi,
                    registry_lookup: &registry_lookup,
                },
            )
        }
        .expect_err("readiness wrapper must reject stale/mismatched invocation plans");

        assert_eq!(
            error,
            FeralScriptCommandCurrentProcessInvocationError::Readiness(
                FeralScriptCommandCurrentProcessReadinessStatus::InvocationPlanMismatch
            )
        );
        assert_eq!(TEST_SCRIPT_ALLOCATOR_SIZE.load(Ordering::Relaxed), 0);
        assert_eq!(TEST_SCRIPT_FACTORY_PARSER.load(Ordering::Relaxed), 0);
        assert_eq!(TEST_SCRIPT_METHOD_OBJECT.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn current_process_memory_helpers_roundtrip_disposable_bytes() {
        let mut memory = [0u8; 8];
        let vmaddr = memory.as_mut_ptr() as usize as u64;

        let wrote = unsafe { write_current_process_memory_bytes(vmaddr, b"m2tweop") };
        let observed = unsafe { read_current_process_memory_bytes(vmaddr, 7) };

        assert!(wrote);
        assert_eq!(observed, Some(b"m2tweop".to_vec()));
        assert_eq!(&memory[..7], b"m2tweop");
    }

    #[test]
    fn current_process_reserved_script_command_executor_uses_live_memory_and_native_adapters() {
        let _guard = CALL_THROUGH_STATE_TEST_LOCK.lock().unwrap();
        let mut invocation_memory = vec![0u8; 0x200];
        let invocation_base = invocation_memory.as_mut_ptr() as usize as u64;
        let mut object_storage = [0u8; 8];
        let object_vmaddr = object_storage.as_mut_ptr() as usize as u64;
        let mut vtable_storage = [0u8; 8];
        let vtable_vmaddr = vtable_storage.as_mut_ptr() as usize as u64;
        let method_vmaddr = test_script_command_object_method as *const () as usize as u64;
        object_storage.copy_from_slice(&vtable_vmaddr.to_le_bytes());
        vtable_storage.copy_from_slice(&method_vmaddr.to_le_bytes());
        TEST_SCRIPT_ALLOCATOR_SIZE.store(0, Ordering::Relaxed);
        TEST_SCRIPT_ALLOCATOR_RETURN.store(invocation_base as usize, Ordering::Relaxed);
        TEST_SCRIPT_FACTORY_PARSER.store(0, Ordering::Relaxed);
        TEST_SCRIPT_FACTORY_RETURN.store(object_vmaddr as usize, Ordering::Relaxed);
        TEST_SCRIPT_METHOD_OBJECT.store(0, Ordering::Relaxed);

        let call_plan = ready_script_command_call_plan_for_tests(0);
        let parser_abi = ready_script_parser_input_abi_for_tests();
        let string_abi = ready_script_parser_unicode_string_abi_for_tests();
        let mut registry_lookup = ready_script_command_registry_lookup_for_tests(0);
        let factory_vmaddr = test_script_command_object_factory as *const () as usize as u64;
        registry_lookup.observed_handler_factory_vmaddr = Some(factory_vmaddr);
        registry_lookup.expected_handler_factory_vmaddr = Some(factory_vmaddr);
        let sizing_allocation = FeralScriptCommandInvocationAllocationPlan::from_components(
            &call_plan,
            &parser_abi,
            &string_abi,
            &registry_lookup,
            Some(invocation_base),
        );
        let mut object_abi = ready_script_command_object_factory_abi_for_tests();
        object_abi.allocation_helper_vmaddr =
            Some(test_script_command_allocator as *const () as usize as u64);
        let reservation =
            FeralScriptCommandInvocationMemoryReservationPlan::from_object_factory_abi(
                &object_abi,
                0,
                sizing_allocation.total_allocation_bytes,
            );

        let report = unsafe {
            feral_execute_current_process_script_command_reserved_guarded_invocation(
                FeralScriptCommandReservedGuardedInvocationPlan {
                    reservation_plan: &reservation,
                    call_plan: &call_plan,
                    parser_abi: &parser_abi,
                    string_abi: &string_abi,
                    registry_lookup: &registry_lookup,
                },
            )
        }
        .expect("current-process wrapper should work against disposable local memory");

        assert_eq!(
            report.status,
            FeralScriptCommandGuardedInvocationReportStatus::ObjectMethodInvoked
        );
        assert_eq!(report.object_vmaddr, Some(object_vmaddr));
        assert_eq!(
            TEST_SCRIPT_ALLOCATOR_SIZE.load(Ordering::Relaxed),
            sizing_allocation.total_allocation_bytes.unwrap()
        );
        assert_eq!(
            TEST_SCRIPT_FACTORY_PARSER.load(Ordering::Relaxed),
            sizing_allocation.parser_input_vmaddr.unwrap() as usize
        );
        assert_eq!(
            TEST_SCRIPT_METHOD_OBJECT.load(Ordering::Relaxed),
            object_vmaddr as usize
        );
        assert_eq!(
            &invocation_memory[..call_plan.full_command.len() + 1],
            b"set_event_counter CounterName 25\0"
        );
    }

    #[test]
    fn runtime_catalog_data_seam_mapping_applies_slide_and_reads_live_windows() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_macho_with_text_and_data_protection(
            0x01 | 0x04,
            0x01 | 0x04,
            0x01 | 0x02 | 0x04,
            0x01 | 0x02,
        );
        let data_base = 0x103a_00000_u64;
        let slide = 0x2222_0000_i64;
        let mut live_data = vec![0u8; 0x90_000];
        let script_offset = usize::try_from(0x103a_09647 - data_base).unwrap();
        let console_offset = usize::try_from(0x103a_84c28 - data_base).unwrap();
        live_data[script_offset..script_offset + 16].copy_from_slice(b"script-data-seam");
        live_data[console_offset..console_offset + 16].copy_from_slice(b"console-data-sea");

        let runtime_plan = probe.feral_runtime_catalog_data_seam_plan_with_reader(
            &bytes,
            slide,
            |runtime_vmaddr, len| {
                let static_vmaddr = runtime_vmaddr.checked_sub(slide as u64)?;
                let offset = usize::try_from(static_vmaddr.checked_sub(data_base)?).ok()?;
                live_data.get(offset..offset + len).map(ToOwned::to_owned)
            },
        );

        assert_eq!(
            runtime_plan.status,
            FeralRuntimeCatalogDataSeamStatus::ReadyForGuardedDataSeamValidation
        );
        assert_eq!(runtime_plan.image_vmaddr_slide, slide);
        assert_eq!(runtime_plan.target_mappings.len(), 2);
        let script = runtime_plan
            .target_mappings
            .iter()
            .find(|mapping| {
                mapping.kind == FeralCatalogDataSeamTargetKind::ScriptRegistrationContext
            })
            .expect("script registration context should map");
        assert_eq!(
            script.status,
            FeralRuntimeCatalogDataSeamTargetStatus::Ready
        );
        assert_eq!(script.static_vmaddr, 0x103a_09647);
        assert_eq!(script.runtime_vmaddr, 0x103a_09647 + slide as u64);
        assert_eq!(script.read_len, 16);
        assert_eq!(script.observed_live_bytes, b"script-data-seam");

        let console = runtime_plan
            .target_mappings
            .iter()
            .find(|mapping| mapping.kind == FeralCatalogDataSeamTargetKind::ConsoleTableBase)
            .expect("console table base should map");
        assert_eq!(
            console.status,
            FeralRuntimeCatalogDataSeamTargetStatus::Ready
        );
        assert_eq!(console.static_vmaddr, 0x103a_84c28);
        assert_eq!(console.runtime_vmaddr, 0x103a_84c28 + slide as u64);
        assert_eq!(console.read_len, MAX_TABLE_ENTRY_BYTES as usize);
        assert_eq!(&console.observed_live_bytes[..16], b"console-data-sea");
    }

    #[test]
    fn runtime_catalog_data_seam_mapping_reports_missing_live_bytes_before_any_write_path() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_macho_with_text_and_data_protection(
            0x01 | 0x04,
            0x01 | 0x04,
            0x01 | 0x02 | 0x04,
            0x01 | 0x02,
        );

        let runtime_plan = probe.feral_runtime_catalog_data_seam_plan_with_reader(
            &bytes,
            0,
            |runtime_vmaddr, len| {
                if runtime_vmaddr == 0x103a_09647 {
                    Some(vec![0x41; len])
                } else {
                    None
                }
            },
        );

        assert_eq!(
            runtime_plan.status,
            FeralRuntimeCatalogDataSeamStatus::MissingLiveBytes
        );
        assert!(runtime_plan.target_mappings.iter().any(|mapping| {
            mapping.command_name == "reset_display"
                && mapping.status == FeralRuntimeCatalogDataSeamTargetStatus::MissingLiveBytes
                && mapping.observed_live_bytes.is_empty()
        }));
    }

    #[test]
    fn runtime_catalog_data_seam_mapping_requires_writable_static_data_plan() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_macho_with_text_and_data_protection(
            0x01 | 0x04,
            0x01 | 0x04,
            0x01,
            0x01,
        );

        let runtime_plan =
            probe.feral_runtime_catalog_data_seam_plan_with_reader(&bytes, 0, |_, _| {
                panic!("runtime memory must not be read when the static data seam is denied")
            });

        assert_eq!(
            runtime_plan.status,
            FeralRuntimeCatalogDataSeamStatus::IncompleteStaticDataSeamPlan
        );
        assert!(runtime_plan.target_mappings.is_empty());
    }

    #[test]
    fn runtime_catalog_data_seam_mapping_rejects_invalid_slide() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_macho_with_text_and_data_protection(
            0x01 | 0x04,
            0x01 | 0x04,
            0x01 | 0x02 | 0x04,
            0x01 | 0x02,
        );

        let runtime_plan = probe.feral_runtime_catalog_data_seam_plan_with_reader(
            &bytes,
            -0x2000_00000_i64,
            |_, _| panic!("runtime memory must not be read after invalid slide"),
        );

        assert_eq!(
            runtime_plan.status,
            FeralRuntimeCatalogDataSeamStatus::InvalidImageSlide
        );
        assert!(runtime_plan.target_mappings.is_empty());
    }

    #[test]
    fn guarded_data_seam_noop_write_plan_selects_ready_runtime_targets() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_macho_with_text_and_data_protection(
            0x01 | 0x04,
            0x01 | 0x04,
            0x01 | 0x02 | 0x04,
            0x01 | 0x02,
        );
        let runtime_plan =
            probe.feral_runtime_catalog_data_seam_plan_with_reader(&bytes, 0, |_, len| {
                Some(vec![0x5a; len])
            });

        let write_plan = runtime_plan.guarded_noop_write_plan(1);

        assert_eq!(
            write_plan.status,
            FeralDataSeamGuardedWritePlanStatus::ReadyForGuardedNoopWrite
        );
        assert_eq!(write_plan.targets.len(), 1);
        let target = &write_plan.targets[0];
        assert_eq!(
            target.kind,
            FeralCatalogDataSeamTargetKind::ScriptRegistrationContext
        );
        assert_eq!(target.write_len, 16);
        assert_eq!(target.restore_bytes, vec![0x5a; target.write_len]);
        assert_eq!(target.probe_bytes, target.restore_bytes);
        assert_eq!(target.runtime_vmaddr, target.static_vmaddr);
    }

    #[test]
    fn guarded_data_seam_write_executor_restores_disposable_memory_after_probe_write() {
        let plan = FeralDataSeamGuardedWritePlan {
            status: FeralDataSeamGuardedWritePlanStatus::ReadyForGuardedNoopWrite,
            targets: vec![FeralDataSeamGuardedWriteTarget {
                command_name: "set_event_counter".to_owned(),
                kind: FeralCatalogDataSeamTargetKind::ScriptRegistrationContext,
                static_vmaddr: 0x103a_09647,
                runtime_vmaddr: 0x2000_1000,
                write_len: 4,
                restore_bytes: vec![0x10, 0x20, 0x30, 0x40],
                probe_bytes: vec![0xaa, 0xbb, 0xcc, 0xdd],
            }],
        };
        let memory = std::cell::RefCell::new(vec![0x10, 0x20, 0x30, 0x40]);
        let writes = std::cell::RefCell::new(Vec::new());

        let report = feral_execute_guarded_data_seam_write_plan(
            &plan,
            |runtime_vmaddr, len| {
                if runtime_vmaddr == 0x2000_1000 {
                    Some(memory.borrow()[..len].to_vec())
                } else {
                    None
                }
            },
            |runtime_vmaddr, bytes| {
                if runtime_vmaddr != 0x2000_1000 || bytes.len() > memory.borrow().len() {
                    return false;
                }
                writes.borrow_mut().push(bytes.to_vec());
                memory.borrow_mut()[..bytes.len()].copy_from_slice(bytes);
                true
            },
        )
        .expect("disposable memory write/restore should succeed");

        assert_eq!(
            report.status,
            FeralDataSeamGuardedWriteReportStatus::Restored
        );
        assert_eq!(report.targets_written, 1);
        assert_eq!(report.targets_restored, 1);
        assert_eq!(
            report.target_reports,
            vec![FeralDataSeamGuardedWriteTargetReport {
                command_name: "set_event_counter".to_owned(),
                kind: FeralCatalogDataSeamTargetKind::ScriptRegistrationContext,
                static_vmaddr: 0x103a_09647,
                runtime_vmaddr: 0x2000_1000,
                write_len: 4,
            }]
        );
        assert_eq!(
            *writes.borrow(),
            vec![vec![0xaa, 0xbb, 0xcc, 0xdd], vec![0x10, 0x20, 0x30, 0x40]]
        );
        assert_eq!(*memory.borrow(), vec![0x10, 0x20, 0x30, 0x40]);
    }

    #[test]
    fn guarded_data_seam_write_executor_rejects_changed_live_bytes_before_probe() {
        let plan = FeralDataSeamGuardedWritePlan {
            status: FeralDataSeamGuardedWritePlanStatus::ReadyForGuardedNoopWrite,
            targets: vec![FeralDataSeamGuardedWriteTarget {
                command_name: "set_event_counter".to_owned(),
                kind: FeralCatalogDataSeamTargetKind::ScriptRegistrationContext,
                static_vmaddr: 0x103a_09647,
                runtime_vmaddr: 0x2000_1000,
                write_len: 2,
                restore_bytes: vec![0x10, 0x20],
                probe_bytes: vec![0xaa, 0xbb],
            }],
        };

        let error = feral_execute_guarded_data_seam_write_plan(
            &plan,
            |_, _| Some(vec![0x99, 0x20]),
            |_, _| panic!("executor must not write after preflight mismatch"),
        )
        .expect_err("changed live bytes should block the guarded write");

        assert_eq!(
            error,
            FeralDataSeamGuardedWriteError::LiveBytesChanged {
                command_name: "set_event_counter".to_owned(),
                kind: FeralCatalogDataSeamTargetKind::ScriptRegistrationContext,
                runtime_vmaddr: 0x2000_1000,
                expected_bytes: vec![0x10, 0x20],
                observed_bytes: vec![0x99, 0x20],
            }
        );
    }

    #[test]
    fn catalog_data_seam_plan_denies_non_writable_data_segments() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_macho_with_text_and_data_protection(
            0x01 | 0x04,
            0x01 | 0x04,
            0x01,
            0x01,
        );

        let data_seam_plan = probe.feral_catalog_data_seam_plan(&bytes);

        assert_eq!(
            data_seam_plan.status,
            FeralCatalogDataSeamPlanStatus::DataSeamDeniedBySegmentProtection
        );
        assert_eq!(data_seam_plan.targets.len(), 2);
        assert!(data_seam_plan.targets.iter().all(|target| {
            target.segment_name.as_deref() == Some("__DATA")
                && target.segment_max_protection == Some(0x01)
                && target.segment_initial_protection == Some(0x01)
                && target.status
                    == FeralCatalogDataSeamTargetStatus::WriteDeniedBySegmentMaxProtection
        }));
    }

    #[test]
    fn dry_run_patch_plan_requires_ready_hook_plan_and_patchable_prologues() {
        let mut command_helper = candidate_command_registration_helper();
        command_helper.function_file_offset = Some(0x260);
        let mut console_helper = candidate_console_table_helper();
        console_helper.function_file_offset = Some(0x2a0);
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence(0x1002_bf6b0),
                relative_call_with_console_table_evidence(0x1004_c27a0),
            ],
            vec![command_helper, console_helper],
        );
        let mut bytes = vec![0u8; 0x300];
        // 12-byte patchable prologue: push rbp; mov rbp,rsp; push r15; push r14;
        // push r13; push r12.
        bytes[0x260..0x26c].copy_from_slice(&[
            0x55, 0x48, 0x89, 0xe5, 0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54,
        ]);
        // 12-byte patchable prologue: push rbp; mov rbp,rsp; push r15; push r14;
        // push r13; push r12.
        bytes[0x2a0..0x2ac].copy_from_slice(&[
            0x55, 0x48, 0x89, 0xe5, 0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54,
        ]);

        let patch_plan = probe.feral_dry_run_patch_plan(&bytes);

        assert_eq!(
            patch_plan.status,
            FeralDryRunPatchPlanStatus::ReadyForDryRunOnly
        );
        assert_eq!(patch_plan.function_patches.len(), 2);
        assert!(patch_plan.function_patches.iter().all(|patch| {
            patch.overwrite_len == 12
                && patch.relocated_instruction_count >= 5
                && patch.patch_encoding == FeralPatchEncoding::X86_64AbsoluteJump12
        }));
        assert!(patch_plan.function_patches.iter().any(|patch| {
            patch.target_vmaddr == 0x1002_bf6b0
                && patch.helper_kind == FeralHelperSignatureKind::CommandRegistration
                && patch.function_file_offset == 0x260
        }));
        assert!(patch_plan.function_patches.iter().any(|patch| {
            patch.target_vmaddr == 0x1004_c27a0
                && patch.helper_kind == FeralHelperSignatureKind::ConsoleTableRegistration
                && patch.function_file_offset == 0x2a0
        }));
    }

    #[test]
    fn inline_patch_protection_plan_allows_segments_with_writable_max_protection() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence(0x1002_bf6b0),
                relative_call_with_console_table_evidence(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_macho_with_text_protection(0x01 | 0x02 | 0x04, 0x01 | 0x04);

        let protection_plan = probe.feral_inline_patch_protection_plan(&bytes);

        assert_eq!(
            protection_plan.status,
            FeralInlinePatchProtectionPlanStatus::ReadyForInlinePatch
        );
        assert_eq!(protection_plan.function_targets.len(), 2);
        assert!(protection_plan.function_targets.iter().all(|target| {
            target.segment_name.as_deref() == Some("__TEXT")
                && target.segment_max_protection == Some(0x01 | 0x02 | 0x04)
                && target.segment_initial_protection == Some(0x01 | 0x04)
                && target.status == FeralFunctionPatchProtectionStatus::WritableMaxProtection
        }));
    }

    #[test]
    fn inline_patch_protection_plan_denies_text_segments_without_writable_max_protection() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence(0x1002_bf6b0),
                relative_call_with_console_table_evidence(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_macho_with_text_protection(0x01 | 0x04, 0x01 | 0x04);

        let protection_plan = probe.feral_inline_patch_protection_plan(&bytes);

        assert_eq!(
            protection_plan.status,
            FeralInlinePatchProtectionPlanStatus::InlinePatchDeniedBySegmentMaxProtection
        );
        assert_eq!(protection_plan.function_targets.len(), 2);
        assert!(protection_plan.function_targets.iter().all(|target| {
            target.segment_name.as_deref() == Some("__TEXT")
                && target.segment_max_protection == Some(0x01 | 0x04)
                && target.segment_initial_protection == Some(0x01 | 0x04)
                && target.status
                    == FeralFunctionPatchProtectionStatus::WriteDeniedBySegmentMaxProtection
        }));
    }

    #[test]
    fn dry_run_patch_plan_rejects_unknown_prologue_before_jump_window() {
        let mut command_helper = candidate_command_registration_helper();
        command_helper.function_file_offset = Some(0x260);
        let mut console_helper = candidate_console_table_helper();
        console_helper.function_file_offset = Some(0x2a0);
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence(0x1002_bf6b0),
                relative_call_with_console_table_evidence(0x1004_c27a0),
            ],
            vec![command_helper, console_helper],
        );
        let mut bytes = vec![0u8; 0x300];
        bytes[0x260..0x264].copy_from_slice(&[0x55, 0x48, 0x89, 0xe5]);
        bytes[0x264] = 0xcc;
        bytes[0x2a0..0x2ac].copy_from_slice(&[
            0x55, 0x48, 0x89, 0xe5, 0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54,
        ]);

        let patch_plan = probe.feral_dry_run_patch_plan(&bytes);

        assert_eq!(
            patch_plan.status,
            FeralDryRunPatchPlanStatus::IncompleteHookPlan
        );
        assert!(patch_plan.function_patches.is_empty());
    }

    #[test]
    fn trampoline_plan_relocates_prologue_and_appends_return_jump_without_patching() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence(0x1002_bf6b0),
                relative_call_with_console_table_evidence(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_bytes();

        let trampoline_plan = probe.feral_trampoline_plan(&bytes);

        assert_eq!(
            trampoline_plan.status,
            FeralTrampolinePlanStatus::ReadyForRuntimeShimResolution
        );
        assert_eq!(trampoline_plan.function_trampolines.len(), 2);
        let command_trampoline = trampoline_plan
            .function_trampolines
            .iter()
            .find(|trampoline| {
                trampoline.helper_kind == FeralHelperSignatureKind::CommandRegistration
            })
            .expect("command helper should have a trampoline plan");
        assert_eq!(command_trampoline.overwrite_len, 15);
        assert_eq!(
            command_trampoline.relocated_prologue_bytes,
            bytes[0x2bf6b0..0x2bf6bf]
        );
        assert_eq!(command_trampoline.return_vmaddr, 0x1002_bf6bf);
        assert_eq!(
            command_trampoline.trampoline_bytes,
            [
                &bytes[0x2bf6b0..0x2bf6bf],
                &x86_64_absolute_jump_bytes(0x1002_bf6bf),
            ]
            .concat()
        );
        assert_eq!(
            command_trampoline.allocation.requested_size,
            command_trampoline.trampoline_bytes.len()
        );
        assert_eq!(
            command_trampoline.allocation.page_aligned_size,
            host_page_aligned_len(command_trampoline.trampoline_bytes.len())
        );
    }

    #[test]
    fn runtime_address_mapping_applies_slide_and_rewrites_trampoline_returns() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence(0x1002_bf6b0),
                relative_call_with_console_table_evidence(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_bytes();
        let slide = 0x1234_5000_i64;

        let mapping_plan =
            probe.feral_runtime_address_mapping_plan_with_reader(&bytes, slide, |vmaddr, len| {
                let static_vmaddr = vmaddr.checked_sub(slide as u64)?;
                let file_offset = match static_vmaddr {
                    0x1002_bf6b0 => 0x2bf6b0,
                    0x1004_c27a0 => 0x4c27a0,
                    _ => return None,
                };
                bytes
                    .get(file_offset..file_offset + len)
                    .map(ToOwned::to_owned)
            });

        assert_eq!(
            mapping_plan.status,
            FeralRuntimeAddressMappingStatus::ReadyForGuardedRuntimeInstall
        );
        assert_eq!(mapping_plan.function_mappings.len(), 2);
        let command = mapping_plan
            .function_mappings
            .iter()
            .find(|mapping| mapping.helper_kind == FeralHelperSignatureKind::CommandRegistration)
            .expect("command helper should map to a live address");
        assert_eq!(command.status, FeralRuntimeFunctionMappingStatus::Ready);
        assert_eq!(command.static_target_vmaddr, 0x1002_bf6b0);
        assert_eq!(command.runtime_target_vmaddr, 0x1002_bf6b0 + slide as u64);
        assert_eq!(command.runtime_return_vmaddr, 0x1002_bf6bf + slide as u64);
        assert_eq!(command.expected_prologue_bytes, bytes[0x2bf6b0..0x2bf6bf]);
        assert_eq!(command.observed_prologue_bytes, bytes[0x2bf6b0..0x2bf6bf]);
        assert_eq!(
            command.runtime_trampoline_bytes,
            [
                &bytes[0x2bf6b0..0x2bf6bf],
                &x86_64_absolute_jump_bytes(0x1002_bf6bf + slide as u64),
            ]
            .concat()
        );
    }

    #[test]
    fn runtime_address_mapping_rejects_live_prologue_mismatch_before_patching() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence(0x1002_bf6b0),
                relative_call_with_console_table_evidence(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_bytes();

        let mapping_plan =
            probe.feral_runtime_address_mapping_plan_with_reader(&bytes, 0, |vmaddr, len| {
                let file_offset = match vmaddr {
                    0x1002_bf6b0 => 0x2bf6b0,
                    0x1004_c27a0 => 0x4c27a0,
                    _ => return None,
                };
                let mut observed = bytes[file_offset..file_offset + len].to_vec();
                if vmaddr == 0x1002_bf6b0 {
                    observed[0] = 0xcc;
                }
                Some(observed)
            });

        assert_eq!(
            mapping_plan.status,
            FeralRuntimeAddressMappingStatus::LivePrologueMismatch
        );
        assert!(mapping_plan.function_mappings.iter().any(|mapping| {
            mapping.helper_kind == FeralHelperSignatureKind::CommandRegistration
                && mapping.status == FeralRuntimeFunctionMappingStatus::LivePrologueMismatch
        }));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn runtime_guarded_hook_harness_patches_and_restores_slide_mapped_disposable_targets() {
        let _guard = CALL_THROUGH_STATE_TEST_LOCK.lock().unwrap();
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence(0x1002_bf6b0),
                relative_call_with_console_table_evidence(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_bytes();
        let command_static = 0x1002_bf6b0_u64;
        let console_static = 0x1004_c27a0_u64;
        let command_offset = 0usize;
        let console_offset = usize::try_from(console_static - command_static).unwrap();
        let mut mapping_bytes = vec![0xcc; console_offset + X86_64_ABSOLUTE_JUMP_BYTES];
        mapping_bytes[command_offset..command_offset + 15]
            .copy_from_slice(&bytes[0x2bf6b0..0x2bf6bf]);
        mapping_bytes[console_offset..console_offset + 12]
            .copy_from_slice(&bytes[0x4c27a0..0x4c27ac]);
        let mut target_mapping = FeralExecutableTrampoline::allocate_writable(&mapping_bytes)
            .expect("disposable runtime target mapping should allocate");
        target_mapping.protect_read_execute().unwrap();
        let slide = i64::try_from(target_mapping.vmaddr() - command_static)
            .expect("test mapping slide should fit i64");
        let mapping_plan =
            probe.feral_runtime_address_mapping_plan_with_reader(&bytes, slide, |vmaddr, len| {
                let base = target_mapping.vmaddr();
                let offset = usize::try_from(vmaddr.checked_sub(base)?).ok()?;
                unsafe { target_mapping.snapshot_bytes() }
                    .get(offset..offset + len)
                    .map(ToOwned::to_owned)
            });
        assert_eq!(
            mapping_plan.status,
            FeralRuntimeAddressMappingStatus::ReadyForGuardedRuntimeInstall
        );

        {
            let harness = unsafe { FeralRuntimeGuardedHookHarness::install(&mapping_plan) }
                .expect("runtime guarded harness should install in disposable mapping");
            assert_eq!(
                harness.status(),
                FeralRuntimeAddressMappingStatus::ReadyForGuardedRuntimeInstall
            );
            assert_eq!(harness.installed_patch_count(), 2);
            assert_eq!(harness.call_through_targets().len(), 2);

            let snapshot = unsafe { target_mapping.snapshot_bytes() };
            assert_eq!(
                &snapshot[command_offset..command_offset + 15],
                nop_padded_absolute_jump(noop_command_registration_shim_vmaddr(), 15)
            );
            assert_eq!(
                &snapshot[console_offset..console_offset + 12],
                x86_64_absolute_jump_bytes(noop_console_table_registration_shim_vmaddr())
            );
        }

        let snapshot = unsafe { target_mapping.snapshot_bytes() };
        assert_eq!(
            &snapshot[command_offset..command_offset + 15],
            &bytes[0x2bf6b0..0x2bf6bf]
        );
        assert_eq!(
            &snapshot[console_offset..console_offset + 12],
            &bytes[0x4c27a0..0x4c27ac]
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn runtime_guarded_hook_harness_rejects_not_ready_mapping_plan() {
        let _guard = CALL_THROUGH_STATE_TEST_LOCK.lock().unwrap();
        let mapping_plan = FeralRuntimeAddressMappingPlan {
            status: FeralRuntimeAddressMappingStatus::LivePrologueMismatch,
            image_vmaddr_slide: 0,
            function_mappings: Vec::new(),
        };

        let error = unsafe { FeralRuntimeGuardedHookHarness::install(&mapping_plan) }
            .expect_err("not-ready mapping must not install");

        assert_eq!(
            error,
            FeralRuntimeGuardedHookHarnessError::AddressMappingNotReady {
                status: FeralRuntimeAddressMappingStatus::LivePrologueMismatch,
            }
        );
    }

    #[test]
    fn noop_shim_harness_materializes_patch_preview_only_when_all_shims_are_resolved() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence(0x1002_bf6b0),
                relative_call_with_console_table_evidence(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_bytes();
        let shim_targets = [
            FeralNoopShimTarget {
                helper_kind: FeralHelperSignatureKind::CommandRegistration,
                shim_vmaddr: 0x1111_2222_3333_4444,
            },
            FeralNoopShimTarget {
                helper_kind: FeralHelperSignatureKind::ConsoleTableRegistration,
                shim_vmaddr: 0x5555_6666_7777_8888,
            },
        ];

        let harness = probe.feral_noop_shim_harness_plan(&bytes, &shim_targets);

        assert_eq!(
            harness.status,
            FeralNoopShimHarnessStatus::ReadyForNoopHarness
        );
        assert_eq!(harness.function_shims.len(), 2);
        let command_shim = harness
            .function_shims
            .iter()
            .find(|shim| shim.helper_kind == FeralHelperSignatureKind::CommandRegistration)
            .expect("command helper should have a no-op shim plan");
        let mut expected_patch = x86_64_absolute_jump_bytes(0x1111_2222_3333_4444).to_vec();
        expected_patch.extend([0x90, 0x90, 0x90]);
        assert_eq!(command_shim.patch_preview_bytes, expected_patch);
        assert_eq!(command_shim.trampoline_return_vmaddr, 0x1002_bf6bf);
    }

    #[test]
    fn noop_shim_harness_stays_incomplete_when_a_shim_symbol_is_missing() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence(0x1002_bf6b0),
                relative_call_with_console_table_evidence(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_bytes();
        let shim_targets = [FeralNoopShimTarget {
            helper_kind: FeralHelperSignatureKind::CommandRegistration,
            shim_vmaddr: 0x1111_2222_3333_4444,
        }];

        let harness = probe.feral_noop_shim_harness_plan(&bytes, &shim_targets);

        assert_eq!(
            harness.status,
            FeralNoopShimHarnessStatus::MissingShimTarget
        );
        assert!(harness.function_shims.is_empty());
    }

    #[test]
    fn runtime_noop_shim_resolver_exposes_stable_exported_symbol_addresses() {
        let targets = feral_resolved_noop_shim_targets();

        assert_eq!(targets.len(), 2);
        assert_ne!(
            noop_command_registration_shim_vmaddr(),
            noop_console_table_registration_shim_vmaddr()
        );
        assert!(targets.iter().any(|target| {
            target.helper_kind == FeralHelperSignatureKind::CommandRegistration
                && target.shim_vmaddr == noop_command_registration_shim_vmaddr()
                && target.shim_vmaddr > 0
        }));
        assert!(targets.iter().any(|target| {
            target.helper_kind == FeralHelperSignatureKind::ConsoleTableRegistration
                && target.shim_vmaddr == noop_console_table_registration_shim_vmaddr()
                && target.shim_vmaddr > 0
        }));
    }

    #[test]
    fn guarded_runtime_install_plan_requires_call_through_trampoline_addresses() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence(0x1002_bf6b0),
                relative_call_with_console_table_evidence(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_bytes();
        let shim_targets = feral_resolved_noop_shim_targets();
        let call_through_targets = [FeralCallThroughTarget {
            helper_kind: FeralHelperSignatureKind::CommandRegistration,
            trampoline_vmaddr: 0x7000_0000_1000,
        }];

        let plan =
            probe.feral_guarded_noop_install_plan(&bytes, &shim_targets, &call_through_targets);

        assert_eq!(
            plan.status,
            FeralGuardedNoopInstallStatus::MissingCallThroughTrampoline
        );
        assert!(plan.function_shims.is_empty());
    }

    #[test]
    fn guarded_runtime_install_plan_pairs_exported_shims_with_call_through_trampolines() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence(0x1002_bf6b0),
                relative_call_with_console_table_evidence(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_bytes();
        let shim_targets = feral_resolved_noop_shim_targets();
        let call_through_targets = [
            FeralCallThroughTarget {
                helper_kind: FeralHelperSignatureKind::CommandRegistration,
                trampoline_vmaddr: 0x7000_0000_1000,
            },
            FeralCallThroughTarget {
                helper_kind: FeralHelperSignatureKind::ConsoleTableRegistration,
                trampoline_vmaddr: 0x7000_0000_2000,
            },
        ];

        let plan =
            probe.feral_guarded_noop_install_plan(&bytes, &shim_targets, &call_through_targets);

        assert_eq!(
            plan.status,
            FeralGuardedNoopInstallStatus::ReadyForGuardedInstall
        );
        assert_eq!(plan.function_shims.len(), 2);
        let command = plan
            .function_shims
            .iter()
            .find(|shim| shim.helper_kind == FeralHelperSignatureKind::CommandRegistration)
            .expect("command shim should be paired");
        assert_eq!(command.shim_vmaddr, noop_command_registration_shim_vmaddr());
        assert_eq!(command.call_through_trampoline_vmaddr, 0x7000_0000_1000);
        assert_eq!(command.trampoline_return_vmaddr, 0x1002_bf6bf);
        assert_eq!(
            command.patch_preview_bytes,
            nop_padded_absolute_jump(command.shim_vmaddr, command.overwrite_len)
        );
    }

    #[test]
    fn call_through_configuration_requires_both_helper_family_trampolines() {
        let _guard = CALL_THROUGH_STATE_TEST_LOCK.lock().unwrap();
        feral_clear_noop_call_throughs();

        let status = unsafe {
            feral_configure_noop_call_throughs(&[FeralCallThroughTarget {
                helper_kind: FeralHelperSignatureKind::CommandRegistration,
                trampoline_vmaddr: symbol_vmaddr(test_command_registration_original as *const ()),
            }])
        };

        assert_eq!(
            status,
            FeralCallThroughConfigurationStatus::MissingConsoleTableRegistration
        );
    }

    #[test]
    fn exported_noop_shims_call_configured_original_helper_trampolines() {
        let _guard = CALL_THROUGH_STATE_TEST_LOCK.lock().unwrap();
        feral_clear_noop_call_throughs();
        TEST_COMMAND_ORIGINAL_CALLS.store(0, Ordering::Relaxed);
        TEST_COMMAND_CONTEXT.store(0, Ordering::Relaxed);
        TEST_COMMAND_HANDLER.store(0, Ordering::Relaxed);
        TEST_COMMAND_NAME_LEN.store(0, Ordering::Relaxed);
        TEST_CONSOLE_ORIGINAL_CALLS.store(0, Ordering::Relaxed);
        TEST_CONSOLE_CONTEXT.store(0, Ordering::Relaxed);
        TEST_CONSOLE_TABLE.store(0, Ordering::Relaxed);
        TEST_CONSOLE_VARIANT.store(0, Ordering::Relaxed);

        let status = unsafe {
            feral_configure_noop_call_throughs(&[
                FeralCallThroughTarget {
                    helper_kind: FeralHelperSignatureKind::CommandRegistration,
                    trampoline_vmaddr: symbol_vmaddr(
                        test_command_registration_original as *const (),
                    ),
                },
                FeralCallThroughTarget {
                    helper_kind: FeralHelperSignatureKind::ConsoleTableRegistration,
                    trampoline_vmaddr: symbol_vmaddr(test_console_table_original as *const ()),
                },
            ])
        };

        assert_eq!(status, FeralCallThroughConfigurationStatus::Ready);

        let command_name = std::ffi::CString::new("set_event_counter").unwrap();
        unsafe {
            m2tweop_macos_noop_command_registration_shim(
                0x1234usize as *mut c_void,
                command_name.as_ptr(),
                0x5678usize as *const c_void,
            );
            m2tweop_macos_noop_console_table_registration_shim(
                0x2345usize as *mut c_void,
                0x6789usize as *mut c_void,
                0x9876usize as *mut c_void,
            );
        }

        assert_eq!(TEST_COMMAND_ORIGINAL_CALLS.load(Ordering::Relaxed), 1);
        assert_eq!(TEST_COMMAND_CONTEXT.load(Ordering::Relaxed), 0x1234);
        assert_eq!(TEST_COMMAND_HANDLER.load(Ordering::Relaxed), 0x5678);
        assert_eq!(
            TEST_COMMAND_NAME_LEN.load(Ordering::Relaxed),
            "set_event_counter".len()
        );
        assert_eq!(TEST_CONSOLE_ORIGINAL_CALLS.load(Ordering::Relaxed), 1);
        assert_eq!(TEST_CONSOLE_CONTEXT.load(Ordering::Relaxed), 0x2345);
        assert_eq!(TEST_CONSOLE_TABLE.load(Ordering::Relaxed), 0x6789);
        assert_eq!(TEST_CONSOLE_VARIANT.load(Ordering::Relaxed), 0x9876);

        feral_clear_noop_call_throughs();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn executable_trampoline_allocation_copies_bytes_and_protects_rx_without_patching() {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence(0x1002_bf6b0),
                relative_call_with_console_table_evidence(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_bytes();
        let trampoline_plan = probe.feral_trampoline_plan(&bytes);
        let command_trampoline = trampoline_plan
            .function_trampolines
            .iter()
            .find(|trampoline| {
                trampoline.helper_kind == FeralHelperSignatureKind::CommandRegistration
            })
            .expect("command helper should have a trampoline plan");

        let mut allocation =
            FeralExecutableTrampoline::allocate_writable(&command_trampoline.trampoline_bytes)
                .expect("disposable trampoline allocation should succeed");

        assert_eq!(allocation.len(), command_trampoline.trampoline_bytes.len());
        assert!(allocation.vmaddr() > 0);
        assert_eq!(
            allocation.protection(),
            FeralTrampolineMemoryProtection::ReadWrite
        );
        assert_eq!(
            unsafe { allocation.snapshot_bytes() },
            command_trampoline.trampoline_bytes
        );

        allocation
            .protect_read_execute()
            .expect("disposable trampoline should become read/execute");

        assert_eq!(
            allocation.protection(),
            FeralTrampolineMemoryProtection::ReadExecute
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn inline_absolute_jump_patch_installs_and_restores_bytes_in_disposable_mapping() {
        let original_bytes = [
            0x55, 0x48, 0x89, 0xe5, 0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x53, 0x48, 0x83, 0xec,
            0x20,
        ];
        let mut allocation = FeralExecutableTrampoline::allocate_writable(&original_bytes)
            .expect("disposable executable mapping should allocate");
        allocation
            .protect_read_execute()
            .expect("disposable mapping should become RX");

        {
            let patch = unsafe {
                FeralInlinePatch::install_x86_64_absolute_jump(
                    allocation.vmaddr(),
                    original_bytes.len(),
                    0x1111_2222_3333_4444,
                )
            }
            .expect("patch should install in disposable mapping");
            let mut expected_patch = x86_64_absolute_jump_bytes(0x1111_2222_3333_4444).to_vec();
            expected_patch.extend([0x90, 0x90, 0x90]);

            assert_eq!(patch.overwrite_len(), original_bytes.len());
            assert_eq!(patch.original_bytes(), original_bytes);
            assert_eq!(unsafe { allocation.snapshot_bytes() }, expected_patch);
        }

        assert_eq!(unsafe { allocation.snapshot_bytes() }, original_bytes);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn guarded_local_hook_harness_wires_trampolines_patches_and_restores_disposable_targets() {
        let _guard = CALL_THROUGH_STATE_TEST_LOCK.lock().unwrap();
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence(0x1002_bf6b0),
                relative_call_with_console_table_evidence(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_bytes();
        let command_original = bytes[0x2bf6b0..0x2bf6bf].to_vec();
        let console_original = bytes[0x4c27a0..0x4c27ac].to_vec();
        let mut command_target = FeralExecutableTrampoline::allocate_writable(&command_original)
            .expect("command disposable target should allocate");
        let mut console_target = FeralExecutableTrampoline::allocate_writable(&console_original)
            .expect("console disposable target should allocate");
        command_target.protect_read_execute().unwrap();
        console_target.protect_read_execute().unwrap();
        let local_targets = [
            FeralLocalPatchTarget {
                helper_kind: FeralHelperSignatureKind::CommandRegistration,
                target_vmaddr: command_target.vmaddr(),
                overwrite_len: command_original.len(),
            },
            FeralLocalPatchTarget {
                helper_kind: FeralHelperSignatureKind::ConsoleTableRegistration,
                target_vmaddr: console_target.vmaddr(),
                overwrite_len: console_original.len(),
            },
        ];

        {
            let harness =
                unsafe { FeralLocalGuardedHookHarness::install(&probe, &bytes, &local_targets) }
                    .expect("local harness should install in disposable mappings");

            assert_eq!(
                harness.status(),
                FeralGuardedNoopInstallStatus::ReadyForGuardedInstall
            );
            assert_eq!(harness.installed_patch_count(), 2);
            assert_eq!(harness.call_through_targets().len(), 2);
            assert!(harness
                .call_through_targets()
                .iter()
                .all(|target| { target.trampoline_vmaddr != 0 }));

            let mut expected_command_patch =
                x86_64_absolute_jump_bytes(noop_command_registration_shim_vmaddr()).to_vec();
            expected_command_patch.extend([0x90, 0x90, 0x90]);
            assert_eq!(
                unsafe { command_target.snapshot_bytes() },
                expected_command_patch
            );
            assert_eq!(
                unsafe { console_target.snapshot_bytes() },
                x86_64_absolute_jump_bytes(noop_console_table_registration_shim_vmaddr())
            );
        }

        assert_eq!(unsafe { command_target.snapshot_bytes() }, command_original);
        assert_eq!(unsafe { console_target.snapshot_bytes() }, console_original);
    }

    fn patchable_helper_bytes() -> Vec<u8> {
        let mut bytes = vec![0u8; 0x4c3000];
        // Installed-binary-shaped command helper prologue:
        // push rbp; mov rbp,rsp; push r15; push r14; push r12; push rbx;
        // sub rsp,0x20. The dry-run window must relocate all 15
        // bytes so the inline jump overwrites only whole instructions.
        bytes[0x2bf6b0..0x2bf6bf].copy_from_slice(&[
            0x55, 0x48, 0x89, 0xe5, 0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x53, 0x48, 0x83, 0xec,
            0x20,
        ]);
        // Console helper prologue reaches the 12-byte absolute-jump window
        // exactly after six whole instructions.
        bytes[0x4c27a0..0x4c27ac].copy_from_slice(&[
            0x55, 0x48, 0x89, 0xe5, 0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54,
        ]);
        bytes
    }

    fn patchable_helper_macho_with_script_handler_body() -> Vec<u8> {
        let mut bytes = patchable_helper_macho_with_text_and_data_protection(
            0x01 | 0x04,
            0x01 | 0x04,
            0x01 | 0x02 | 0x04,
            0x01 | 0x02,
        );
        let mut cursor = 0x10d670usize;
        // Installed-handler-shaped prefix for `set_event_counter`.
        write_test_bytes(
            &mut bytes,
            &mut cursor,
            &[
                0x55, 0x48, 0x89, 0xe5, 0x41, 0x57, 0x41, 0x56, 0x53, 0x48, 0x83, 0xec, 0x28, 0x49,
                0x89, 0xfe,
            ],
        );
        write_test_relative_call(&mut bytes, &mut cursor, 0x1002_3fe00);
        write_test_bytes(
            &mut bytes,
            &mut cursor,
            &[
                0x48, 0x89, 0xf7, // mov rdi,r14
            ],
        );
        write_test_relative_call(&mut bytes, &mut cursor, 0x1002_40330);
        write_test_bytes(
            &mut bytes,
            &mut cursor,
            &[
                0xbf, 0x48, 0x00, 0x00, 0x00, // mov edi,0x48
            ],
        );
        write_test_relative_call(&mut bytes, &mut cursor, 0x101a_4c4d9);
        write_test_bytes(
            &mut bytes,
            &mut cursor,
            &[
                0x48, 0x89, 0xc3, // mov rbx,rax
                0x48, 0x89, 0xdf, // mov rdi,rbx
                0x4c, 0x89, 0xf6, // mov rsi,r14
            ],
        );
        write_test_relative_call(&mut bytes, &mut cursor, 0x1002_bf7c0);
        write_test_bytes(
            &mut bytes,
            &mut cursor,
            &[
                0x48, 0x8d, 0x05, 0xc9, 0xf1, 0xdf, 0x1c, // lea vtable(%rip),rax
                0x48, 0x89, 0x03, // mov [rbx],rax
                0x44, 0x89, 0x7b, 0x40, // mov [rbx+0x40],r15d
                0x48, 0x89, 0xd8, // mov rax,rbx
                0xc3,
            ],
        );
        let mut registry_cursor = 0x2bf6bfusize;
        write_test_bytes(
            &mut bytes,
            &mut registry_cursor,
            &[
                0x48, 0x89, 0xd3, // mov rbx,rdx
                0x49, 0x89, 0xf7, // mov r15,rsi
                0x4c, 0x8b, 0x35, 0xdc, 0x39, 0x76, 0x03, // mov r14,[rip+...]
                0xbf, 0x28, 0x00, 0x00, 0x00, // mov edi,0x28
            ],
        );
        write_test_relative_call(&mut bytes, &mut registry_cursor, 0x101a_4c4d9);
        write_test_bytes(
            &mut bytes,
            &mut registry_cursor,
            &[
                0xbf, 0xf0, 0x00, 0x00, 0x00, // mov edi,0xf0
            ],
        );
        write_test_relative_call(&mut bytes, &mut registry_cursor, 0x101a_4c4d3);
        write_test_bytes(
            &mut bytes,
            &mut registry_cursor,
            &[
                0x4c, 0x89, 0x35, 0xc1, 0x39, 0x76, 0x03, // mov [rip+...],r14
            ],
        );
        write_test_relative_call(&mut bytes, &mut registry_cursor, 0x1002_befd0);
        bytes[0x23fe00..0x23fe09].copy_from_slice(&[
            0x48, 0x8b, 0x77, 0x10, // mov rsi,[rdi+0x10]
            0x48, 0x8b, 0x47, 0x20, // mov rax,[rdi+0x20]
            0xc3,
        ]);
        bytes[0x240330..0x240335].copy_from_slice(&[
            0x48, 0x8b, 0x4f, 0x20, // mov rcx,[rdi+0x20]
            0xc3,
        ]);
        bytes[0x2402b0..0x2402b5].copy_from_slice(&[
            0x48, 0x8b, 0x4f, 0x20, // mov rcx,[rdi+0x20]
            0xc3,
        ]);
        let mut constructor_cursor = 0x2bf7c0usize;
        write_test_bytes(
            &mut bytes,
            &mut constructor_cursor,
            &[
                0x55, // push rbp
                0x48, 0x89, 0xe5, // mov rbp,rsp
                0x41, 0x57, // push r15
                0x41, 0x56, // push r14
                0x53, // push rbx
                0x49, 0x89, 0xf7, // mov r15,rsi
                0x49, 0x89, 0xfe, // mov r14,rdi
                0x8b, 0x46, 0x30, // mov eax,[rsi+0x30]
                0x48, 0x8d, 0x5f, 0x18, // lea rbx,[rdi+0x18]
                0x48, 0x89, 0xf7, // mov rdi,rsi
            ],
        );
        write_test_relative_call(&mut bytes, &mut constructor_cursor, 0x1002_3f8b0);
        write_test_bytes(
            &mut bytes,
            &mut constructor_cursor,
            &[
                0x48, 0x89, 0xdf, // mov rdi,rbx
                0x48, 0x89, 0xc6, // mov rsi,rax
            ],
        );
        write_test_relative_call(&mut bytes, &mut constructor_cursor, 0x1002_3f210);
        write_test_bytes(
            &mut bytes,
            &mut constructor_cursor,
            &[
                0x48, 0x8b, 0x46, 0x40, // mov rax,[rsi+0x40]
                0x48, 0x8b, 0x46, 0x38, // mov rax,[rsi+0x38]
                0xc3,
            ],
        );
        let mut path_helper_cursor = 0x23f8b0usize;
        write_test_bytes(
            &mut bytes,
            &mut path_helper_cursor,
            &[
                0x55, // push rbp
                0x48, 0x89, 0xe5, // mov rbp,rsp
                0x53, // push rbx
                0x48, 0x89, 0xfb, // mov rbx,rdi
                0x48, 0x83, 0xc3, 0x18, // add rbx,0x18
                0x48, 0x89, 0xdf, // mov rdi,rbx
            ],
        );
        write_test_relative_call(&mut bytes, &mut path_helper_cursor, 0x1002_40330);
        write_test_bytes(
            &mut bytes,
            &mut path_helper_cursor,
            &[
                0x48, 0x89, 0xdf, // mov rdi,rbx
            ],
        );
        write_test_relative_call(&mut bytes, &mut path_helper_cursor, 0x1002_402b0);
        write_test_bytes(
            &mut bytes,
            &mut path_helper_cursor,
            &[
                0x48, 0x89, 0xdf, // mov rdi,rbx
            ],
        );
        write_test_relative_call(&mut bytes, &mut path_helper_cursor, 0x1002_40330);
        write_test_bytes(&mut bytes, &mut path_helper_cursor, &[0xc3]);
        bytes[0x23f210] = 0xc3;
        bytes
    }

    fn write_test_bytes(bytes: &mut [u8], cursor: &mut usize, value: &[u8]) {
        bytes[*cursor..*cursor + value.len()].copy_from_slice(value);
        *cursor += value.len();
    }

    fn write_test_relative_call(bytes: &mut [u8], cursor: &mut usize, target_vmaddr: u64) {
        let call_vmaddr = 0x1_0000_0000u64 + *cursor as u64;
        let displacement =
            i64::try_from(target_vmaddr).unwrap() - i64::try_from(call_vmaddr + 5).unwrap();
        bytes[*cursor] = 0xe8;
        bytes[*cursor + 1..*cursor + 5].copy_from_slice(&(displacement as i32).to_le_bytes());
        *cursor += 5;
    }

    fn patchable_helper_macho_with_text_protection(maxprot: i32, initprot: i32) -> Vec<u8> {
        let mut bytes = patchable_helper_bytes();
        let filesize = bytes.len() as u64;

        bytes[0..4].copy_from_slice(MH_MAGIC_64_LE);
        bytes[4..8].copy_from_slice(CPU_TYPE_X86_64_LE);
        bytes[8..12].copy_from_slice(&0u32.to_le_bytes()); // cpusubtype
        bytes[12..16].copy_from_slice(&2u32.to_le_bytes()); // MH_EXECUTE
        bytes[16..20].copy_from_slice(&1u32.to_le_bytes()); // ncmds
        bytes[20..24].copy_from_slice(&(SEGMENT_COMMAND_64_SIZE as u32).to_le_bytes());
        bytes[24..28].copy_from_slice(&0u32.to_le_bytes()); // flags
        bytes[28..32].copy_from_slice(&0u32.to_le_bytes()); // reserved

        let command_offset = MACH_HEADER_64_SIZE;
        bytes[command_offset..command_offset + 4].copy_from_slice(&LC_SEGMENT_64.to_le_bytes());
        bytes[command_offset + 4..command_offset + 8]
            .copy_from_slice(&(SEGMENT_COMMAND_64_SIZE as u32).to_le_bytes());
        for byte in &mut bytes[command_offset + 8..command_offset + 24] {
            *byte = 0;
        }
        bytes[command_offset + 8..command_offset + 14].copy_from_slice(b"__TEXT");
        bytes[command_offset + 24..command_offset + 32]
            .copy_from_slice(&0x1_0000_0000u64.to_le_bytes());
        bytes[command_offset + 32..command_offset + 40].copy_from_slice(&filesize.to_le_bytes());
        bytes[command_offset + 40..command_offset + 48].copy_from_slice(&0u64.to_le_bytes());
        bytes[command_offset + 48..command_offset + 56].copy_from_slice(&filesize.to_le_bytes());
        bytes[command_offset + 56..command_offset + 60].copy_from_slice(&maxprot.to_le_bytes());
        bytes[command_offset + 60..command_offset + 64].copy_from_slice(&initprot.to_le_bytes());
        bytes[command_offset + 64..command_offset + 68].copy_from_slice(&0u32.to_le_bytes());
        bytes[command_offset + 68..command_offset + 72].copy_from_slice(&0u32.to_le_bytes());

        bytes
    }

    fn patchable_helper_macho_with_text_and_data_protection(
        text_maxprot: i32,
        text_initprot: i32,
        data_maxprot: i32,
        data_initprot: i32,
    ) -> Vec<u8> {
        let mut bytes = patchable_helper_bytes();
        let filesize = bytes.len() as u64;

        bytes[0..4].copy_from_slice(MH_MAGIC_64_LE);
        bytes[4..8].copy_from_slice(CPU_TYPE_X86_64_LE);
        bytes[8..12].copy_from_slice(&0u32.to_le_bytes()); // cpusubtype
        bytes[12..16].copy_from_slice(&2u32.to_le_bytes()); // MH_EXECUTE
        bytes[16..20].copy_from_slice(&2u32.to_le_bytes()); // ncmds
        bytes[20..24].copy_from_slice(&((SEGMENT_COMMAND_64_SIZE * 2) as u32).to_le_bytes());
        bytes[24..28].copy_from_slice(&0u32.to_le_bytes()); // flags
        bytes[28..32].copy_from_slice(&0u32.to_le_bytes()); // reserved

        write_segment_command_64(
            &mut bytes,
            MACH_HEADER_64_SIZE,
            TestSegmentCommand {
                segname: "__TEXT",
                vmaddr: 0x1_0000_0000,
                vmsize: 0x0060_0000,
                fileoff: 0,
                filesize,
                maxprot: text_maxprot,
                initprot: text_initprot,
            },
        );
        write_segment_command_64(
            &mut bytes,
            MACH_HEADER_64_SIZE + SEGMENT_COMMAND_64_SIZE,
            TestSegmentCommand {
                segname: "__DATA",
                vmaddr: 0x103a_00000,
                vmsize: 0x0010_0000,
                fileoff: 0,
                filesize: 0,
                maxprot: data_maxprot,
                initprot: data_initprot,
            },
        );

        bytes
    }

    struct TestSegmentCommand {
        segname: &'static str,
        vmaddr: u64,
        vmsize: u64,
        fileoff: u64,
        filesize: u64,
        maxprot: i32,
        initprot: i32,
    }

    fn write_segment_command_64(
        bytes: &mut [u8],
        command_offset: usize,
        command: TestSegmentCommand,
    ) {
        bytes[command_offset..command_offset + 4].copy_from_slice(&LC_SEGMENT_64.to_le_bytes());
        bytes[command_offset + 4..command_offset + 8]
            .copy_from_slice(&(SEGMENT_COMMAND_64_SIZE as u32).to_le_bytes());
        for byte in &mut bytes[command_offset + 8..command_offset + 24] {
            *byte = 0;
        }
        bytes[command_offset + 8..command_offset + 8 + command.segname.len()]
            .copy_from_slice(command.segname.as_bytes());
        bytes[command_offset + 24..command_offset + 32]
            .copy_from_slice(&command.vmaddr.to_le_bytes());
        bytes[command_offset + 32..command_offset + 40]
            .copy_from_slice(&command.vmsize.to_le_bytes());
        bytes[command_offset + 40..command_offset + 48]
            .copy_from_slice(&command.fileoff.to_le_bytes());
        bytes[command_offset + 48..command_offset + 56]
            .copy_from_slice(&command.filesize.to_le_bytes());
        bytes[command_offset + 56..command_offset + 60]
            .copy_from_slice(&command.maxprot.to_le_bytes());
        bytes[command_offset + 60..command_offset + 64]
            .copy_from_slice(&command.initprot.to_le_bytes());
        bytes[command_offset + 64..command_offset + 68].copy_from_slice(&0u32.to_le_bytes());
        bytes[command_offset + 68..command_offset + 72].copy_from_slice(&0u32.to_le_bytes());
    }

    fn ready_dispatch_layout_plan_for_tests() -> FeralDispatchDataLayoutPlan {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_macho_with_text_and_data_protection(
            0x01 | 0x04,
            0x01 | 0x04,
            0x01 | 0x02 | 0x04,
            0x01 | 0x02,
        );
        probe.feral_dispatch_data_layout_plan(&bytes)
    }

    fn ready_dispatch_layout_and_runtime_data_plan_for_tests(
        slide: i64,
    ) -> (FeralDispatchDataLayoutPlan, FeralRuntimeCatalogDataSeamPlan) {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_macho_with_text_and_data_protection(
            0x01 | 0x04,
            0x01 | 0x04,
            0x01 | 0x02 | 0x04,
            0x01 | 0x02,
        );
        let layout_plan = probe.feral_dispatch_data_layout_plan(&bytes);
        let runtime_plan =
            probe.feral_runtime_catalog_data_seam_plan_with_reader(&bytes, slide, |_, len| {
                Some(vec![0x42; len])
            });
        (layout_plan, runtime_plan)
    }

    fn focused_probe_with_helpers(
        calls: Vec<RelativeCall>,
        helpers: Vec<CandidateHelperFunction>,
    ) -> MacOsHookProbe {
        MacOsHookProbe {
            architecture: ProcessArchitecture::X86_64,
            required_command_anchors: vec![HookAnchor {
                name: "set_event_counter",
                present: true,
                file_offset: Some(0x100),
                unslid_vmaddr: Some(0x1_0000_0100),
                rip_relative_xrefs: vec![RipRelativeXref {
                    source_section: "__TEXT,__text".to_owned(),
                    displacement_file_offset: 0x200,
                    displacement_vmaddr: 0x1_0000_0200,
                    instruction: None,
                    nearby_relative_calls: calls,
                    function_start_vmaddr: Some(0x1_0000_0200),
                    next_function_start_vmaddr: Some(0x1_0000_0300),
                    offset_from_function_start: Some(0),
                }],
            }],
            optional_command_anchors: Vec::new(),
            structural_hook_anchors: Vec::new(),
            candidate_helper_functions: helpers,
        }
    }

    fn ready_script_command_registry_abi_for_tests() -> FeralScriptCommandRegistryAbiPlan {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_macho_with_script_handler_body();
        probe.feral_script_command_registry_abi(&bytes, "set_event_counter")
    }

    fn ready_script_command_object_factory_abi_for_tests() -> FeralScriptCommandObjectFactoryAbi {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_macho_with_script_handler_body();
        probe.feral_script_command_object_factory_abi(&bytes, "set_event_counter")
    }

    fn ready_script_parser_input_abi_for_tests() -> FeralScriptParserInputAbi {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_macho_with_script_handler_body();
        probe.feral_script_parser_input_abi(&bytes, "set_event_counter")
    }

    fn ready_script_parser_unicode_string_abi_for_tests() -> FeralScriptParserUnicodeStringAbi {
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_macho_with_script_handler_body();
        probe.feral_script_parser_unicode_string_abi(&bytes, "set_event_counter")
    }

    fn utf16_nul_string_from_bytes(bytes: &[u8], offset: usize) -> Option<String> {
        let mut code_units = Vec::new();
        let mut cursor = offset;
        loop {
            let code_unit = read_u16_le(bytes, cursor)?;
            if code_unit == 0 {
                break;
            }
            code_units.push(code_unit);
            cursor = cursor.checked_add(2)?;
        }
        String::from_utf16(&code_units).ok()
    }

    fn ready_script_command_call_plan_for_tests(slide: i64) -> FeralScriptCommandCallPlan {
        FeralScriptCommandCallPlan {
            status: FeralScriptCommandCallPlanStatus::ReadyForGuardedExecutor,
            command_name: "set_event_counter".to_owned(),
            args: "CounterName 25".to_owned(),
            full_command: "set_event_counter CounterName 25".to_owned(),
            fake_text_start_offset: "set_event_counter".len() + 0x8,
            runtime_registration_context_vmaddr: Some(0x103a_09647 + slide as u64),
            handler_runtime_vmaddr: Some(0x1001_0d670 + slide as u64),
            helper_runtime_vmaddr: Some(0x1002_bf6b0 + slide as u64),
            source_upstream: Some("M2TWEOP Code/M2TWEOP library/types/gameHelpers.cpp:488-529"),
        }
    }

    fn ready_runtime_script_command_registry_plan_for_tests(
        slide: i64,
        live_registry_vmaddr: u64,
    ) -> FeralRuntimeScriptCommandRegistryPlan {
        ready_script_command_registry_abi_for_tests().with_runtime_reader(slide, |vmaddr, len| {
            assert_eq!(vmaddr, 0x103a_230a8 + slide as u64);
            assert_eq!(len, 8);
            Some(live_registry_vmaddr.to_le_bytes().to_vec())
        })
    }

    fn ready_script_command_registry_lookup_for_tests(
        slide: i64,
    ) -> FeralRuntimeScriptCommandRegistryLookupPlan {
        let live_registry = 0x7000_1000_u64;
        let entries = 0x7000_2000_u64;
        let target_name = 0x7000_3000_u64;
        let runtime_plan =
            ready_runtime_script_command_registry_plan_for_tests(slide, live_registry);
        let expected_class_pointer = 0x101c_7e19c + slide as u64;
        let mut memory = script_registry_memory_for_tests(
            live_registry,
            entries,
            &[(
                target_name,
                expected_class_pointer,
                0x1001_0d670 + slide as u64,
            )],
            &[(target_name, "set_event_counter")],
        );
        insert_registration_context_class_pointer_for_tests(
            &mut memory,
            slide,
            expected_class_pointer,
        );
        runtime_plan.lookup_command_class_with_reader(|vmaddr, len| {
            read_mock_live_memory(&memory, vmaddr, len)
        })
    }

    fn ready_script_command_invocation_allocation_plan_for_tests(
    ) -> FeralScriptCommandInvocationAllocationPlan {
        FeralScriptCommandInvocationAllocationPlan::from_components(
            &ready_script_command_call_plan_for_tests(0),
            &ready_script_parser_input_abi_for_tests(),
            &ready_script_parser_unicode_string_abi_for_tests(),
            &ready_script_command_registry_lookup_for_tests(0),
            Some(0x7100_0000),
        )
    }

    fn ready_script_command_invocation_memory_reservation_plan_for_tests(
    ) -> FeralScriptCommandInvocationMemoryReservationPlan {
        let sizing_allocation = ready_script_command_invocation_allocation_plan_for_tests();
        FeralScriptCommandInvocationMemoryReservationPlan::from_object_factory_abi(
            &ready_script_command_object_factory_abi_for_tests(),
            0,
            sizing_allocation.total_allocation_bytes,
        )
    }

    fn ready_script_command_invocation_allocation_report_for_tests(
        plan: &FeralScriptCommandInvocationAllocationPlan,
    ) -> FeralScriptCommandInvocationAllocationReport {
        FeralScriptCommandInvocationAllocationReport {
            status: FeralScriptCommandInvocationAllocationReportStatus::CopiedAndVerified,
            command_name: plan.command_name.clone(),
            allocations_written: plan.allocations.len(),
            total_written_bytes: plan.allocations.iter().map(|chunk| chunk.bytes.len()).sum(),
            parser_input_vmaddr: plan.parser_input_vmaddr,
            handler_factory_vmaddr: plan.handler_factory_vmaddr,
        }
    }

    fn ready_script_command_object_factory_invocation_plan_for_tests(
    ) -> FeralScriptCommandObjectFactoryInvocationPlan {
        let allocation = ready_script_command_invocation_allocation_plan_for_tests();
        let allocation_report =
            ready_script_command_invocation_allocation_report_for_tests(&allocation);
        FeralScriptCommandObjectFactoryInvocationPlan::from_verified_allocation(
            &allocation,
            &allocation_report,
        )
    }

    fn ready_script_command_object_factory_invocation_report_for_tests(
        plan: &FeralScriptCommandObjectFactoryInvocationPlan,
    ) -> FeralScriptCommandObjectFactoryInvocationReport {
        FeralScriptCommandObjectFactoryInvocationReport {
            status: FeralScriptCommandObjectFactoryInvocationReportStatus::ObjectCreated,
            command_name: plan.command_name.clone(),
            parser_input_vmaddr: plan.parser_input_vmaddr.unwrap(),
            handler_factory_vmaddr: plan.handler_factory_vmaddr.unwrap(),
            object_vmaddr: Some(0x7300_0000),
        }
    }

    fn script_registry_memory_for_tests(
        live_registry_vmaddr: u64,
        entries_vmaddr: u64,
        entries: &[(u64, u64, u64)],
        strings: &[(u64, &str)],
    ) -> BTreeMap<u64, Vec<u8>> {
        let mut memory = BTreeMap::new();
        let mut header = vec![0; SCRIPT_REGISTRY_HEADER_BYTES];
        header[SCRIPT_REGISTRY_CAPACITY_OFFSET..SCRIPT_REGISTRY_CAPACITY_OFFSET + 4]
            .copy_from_slice(&(entries.len() as u32).to_le_bytes());
        header[SCRIPT_REGISTRY_ENTRIES_POINTER_OFFSET..SCRIPT_REGISTRY_ENTRIES_POINTER_OFFSET + 8]
            .copy_from_slice(&entries_vmaddr.to_le_bytes());
        memory.insert(live_registry_vmaddr, header);

        let mut entry_bytes = vec![0; entries.len() * SCRIPT_REGISTRY_ENTRY_STRIDE_BYTES];
        for (index, (name_vmaddr, class_pointer_vmaddr, handler_factory_vmaddr)) in
            entries.iter().copied().enumerate()
        {
            let offset = index * SCRIPT_REGISTRY_ENTRY_STRIDE_BYTES;
            entry_bytes[offset + SCRIPT_REGISTRY_ENTRY_NAME_OFFSET
                ..offset + SCRIPT_REGISTRY_ENTRY_NAME_OFFSET + 8]
                .copy_from_slice(&name_vmaddr.to_le_bytes());
            entry_bytes[offset + SCRIPT_REGISTRY_ENTRY_CLASS_POINTER_OFFSET
                ..offset + SCRIPT_REGISTRY_ENTRY_CLASS_POINTER_OFFSET + 8]
                .copy_from_slice(&class_pointer_vmaddr.to_le_bytes());
            entry_bytes[offset + SCRIPT_REGISTRY_ENTRY_HANDLER_FACTORY_OFFSET
                ..offset + SCRIPT_REGISTRY_ENTRY_HANDLER_FACTORY_OFFSET + 8]
                .copy_from_slice(&handler_factory_vmaddr.to_le_bytes());
        }
        memory.insert(entries_vmaddr, entry_bytes);

        for (vmaddr, value) in strings {
            let mut bytes = value.as_bytes().to_vec();
            bytes.push(0);
            memory.insert(*vmaddr, bytes);
        }
        memory
    }

    fn insert_registration_context_class_pointer_for_tests(
        memory: &mut BTreeMap<u64, Vec<u8>>,
        slide: i64,
        class_pointer_vmaddr: u64,
    ) {
        let mut bytes = vec![0; 16];
        bytes[..8].copy_from_slice(&class_pointer_vmaddr.to_le_bytes());
        memory.insert(0x103a_09647 + slide as u64, bytes);
    }

    fn read_mock_live_memory(
        memory: &BTreeMap<u64, Vec<u8>>,
        vmaddr: u64,
        len: usize,
    ) -> Option<Vec<u8>> {
        for (base, bytes) in memory {
            let offset = usize::try_from(vmaddr.checked_sub(*base)?).ok()?;
            if offset <= bytes.len() && bytes.len().saturating_sub(offset) >= len {
                return Some(bytes[offset..offset + len].to_vec());
            }
        }
        None
    }

    fn relative_call_with_command_registration_evidence_with_context(
        target_vmaddr: u64,
    ) -> RelativeCall {
        let mut call = relative_call_with_command_registration_evidence(target_vmaddr);
        call.argument_setups.insert(
            0,
            CallArgumentSetup {
                argument_index: 1,
                register: "rdi".to_owned(),
                source_kind: CallArgumentSetupKind::RipRelativeAddress,
                source_register: None,
                source_section: "__TEXT,__text".to_owned(),
                instruction_file_offset: 0x11870a,
                instruction_vmaddr: 0x1001_1870a,
                opcode_bytes: vec![0x48, 0x8d, 0x3d],
                target_file_offset: Some(0x96047),
                target_vmaddr: Some(0x103a_09647),
                target_section: Some("__DATA,__common".to_owned()),
                target_preview: None,
            },
        );
        call
    }

    fn relative_call_with_command_registration_evidence(target_vmaddr: u64) -> RelativeCall {
        RelativeCall {
            call_file_offset: 0x11871f,
            call_vmaddr: 0x1001_1871f,
            target_vmaddr,
            target_function_start_vmaddr: Some(target_vmaddr),
            target_next_function_start_vmaddr: Some(target_vmaddr + 0xd0),
            offset_from_xref_instruction_start: Some(0x0e),
            direct_argument_xrefs: Vec::new(),
            argument_setups: vec![
                CallArgumentSetup {
                    argument_index: 2,
                    register: "rsi".to_owned(),
                    source_kind: CallArgumentSetupKind::RipRelativeAddress,
                    source_register: None,
                    source_section: "__TEXT,__text".to_owned(),
                    instruction_file_offset: 0x118711,
                    instruction_vmaddr: 0x1001_18711,
                    opcode_bytes: vec![0x48, 0x8d, 0x35],
                    target_file_offset: Some(0x1c7e19c),
                    target_vmaddr: Some(0x101c_7e19c),
                    target_section: Some("__TEXT,__cstring".to_owned()),
                    target_preview: Some("set_event_counter".to_owned()),
                },
                CallArgumentSetup {
                    argument_index: 3,
                    register: "rdx".to_owned(),
                    source_kind: CallArgumentSetupKind::RipRelativeAddress,
                    source_register: None,
                    source_section: "__TEXT,__text".to_owned(),
                    instruction_file_offset: 0x118718,
                    instruction_vmaddr: 0x1001_18718,
                    opcode_bytes: vec![0x48, 0x8d, 0x15],
                    target_file_offset: Some(0x10d670),
                    target_vmaddr: Some(0x1001_0d670),
                    target_section: Some("__TEXT,__text".to_owned()),
                    target_preview: None,
                },
            ],
            staged_string_xrefs: Vec::new(),
            table_entry_candidate: None,
        }
    }

    fn relative_call_with_console_table_evidence(target_vmaddr: u64) -> RelativeCall {
        RelativeCall {
            call_file_offset: 0x4db5ca,
            call_vmaddr: 0x1004_db5ca,
            target_vmaddr,
            target_function_start_vmaddr: Some(target_vmaddr),
            target_next_function_start_vmaddr: Some(target_vmaddr + 0x1a0),
            offset_from_xref_instruction_start: Some(0x30),
            direct_argument_xrefs: Vec::new(),
            argument_setups: vec![
                CallArgumentSetup {
                    argument_index: 1,
                    register: "rdi".to_owned(),
                    source_kind: CallArgumentSetupKind::RegisterMove,
                    source_register: Some("rbx".to_owned()),
                    source_section: "__TEXT,__text".to_owned(),
                    instruction_file_offset: 0x4db5c7,
                    instruction_vmaddr: 0x1004_db5c7,
                    opcode_bytes: vec![0x48, 0x89, 0xdf],
                    target_file_offset: None,
                    target_vmaddr: None,
                    target_section: None,
                    target_preview: None,
                },
                CallArgumentSetup {
                    argument_index: 2,
                    register: "rsi".to_owned(),
                    source_kind: CallArgumentSetupKind::RipRelativeAddress,
                    source_register: None,
                    source_section: "__TEXT,__text".to_owned(),
                    instruction_file_offset: 0x4db593,
                    instruction_vmaddr: 0x1004_db593,
                    opcode_bytes: vec![0x48, 0x8d, 0x35],
                    target_file_offset: Some(0x884d0),
                    target_vmaddr: Some(0x103a_84c20),
                    target_section: Some("__DATA,__common".to_owned()),
                    target_preview: None,
                },
            ],
            staged_string_xrefs: Vec::new(),
            table_entry_candidate: Some(CallTableEntryCandidate {
                helper_target_vmaddr: target_vmaddr,
                entry_base_file_offset: 0x884d8,
                entry_base_vmaddr: 0x103a_84c28,
                entry_section: "__DATA,__common".to_owned(),
                string_fields: Vec::new(),
                immediate_fields: Vec::new(),
                register_fields: Vec::new(),
            }),
        }
    }

    fn relative_call_with_console_table_evidence_with_strings(target_vmaddr: u64) -> RelativeCall {
        let mut call = relative_call_with_console_table_evidence(target_vmaddr);
        call.table_entry_candidate = Some(CallTableEntryCandidate {
            helper_target_vmaddr: target_vmaddr,
            entry_base_file_offset: 0x884d8,
            entry_base_vmaddr: 0x103a_84c28,
            entry_section: "__DATA,__common".to_owned(),
            string_fields: vec![
                TableStringField {
                    field_offset: 0,
                    source_file_offset: 0x4db590,
                    source_vmaddr: 0x1004_db590,
                    string_file_offset: 0x1c02abc,
                    string_vmaddr: 0x101c_02abc,
                    string_section: "__TEXT,__cstring".to_owned(),
                    preview: "reset_display".to_owned(),
                },
                TableStringField {
                    field_offset: 8,
                    source_file_offset: 0x4db5a0,
                    source_vmaddr: 0x1004_db5a0,
                    string_file_offset: 0x1c02ad0,
                    string_vmaddr: 0x101c_02ad0,
                    string_section: "__TEXT,__cstring".to_owned(),
                    preview: "reset_display:\\nForces display reset".to_owned(),
                },
            ],
            immediate_fields: Vec::new(),
            register_fields: vec![TableRegisterField {
                field_offset: 0x10,
                store_file_offset: 0x4db5b8,
                store_vmaddr: 0x1004_db5b8,
                register: "rax".to_owned(),
                constant_i64: Some(-4_294_967_281),
            }],
        });
        call
    }

    fn candidate_command_registration_helper() -> CandidateHelperFunction {
        CandidateHelperFunction {
            target_vmaddr: 0x1002_bf6b0,
            observed_call_sites: 20,
            anchor_names: vec!["set_event_counter", "create_unit"],
            function_start_vmaddr: Some(0x1002_bf6b0),
            next_function_start_vmaddr: Some(0x1002_bf780),
            function_file_offset: Some(0x2bf6b0),
            function_byte_len: Some(0xd0),
            rip_relative_string_xrefs: Vec::new(),
            relative_calls: Vec::new(),
            register_moves: vec![
                FunctionRegisterMove {
                    destination_register: "rbx".to_owned(),
                    source_register: "rdx".to_owned(),
                    instruction_file_offset: 0x2bf6bf,
                    instruction_vmaddr: 0x1002_bf6bf,
                    opcode_bytes: vec![0x48, 0x89, 0xd3],
                },
                FunctionRegisterMove {
                    destination_register: "r15".to_owned(),
                    source_register: "rsi".to_owned(),
                    instruction_file_offset: 0x2bf6c2,
                    instruction_vmaddr: 0x1002_bf6c2,
                    opcode_bytes: vec![0x49, 0x89, 0xf7],
                },
            ],
            memory_accesses: Vec::new(),
        }
    }

    fn candidate_console_table_helper() -> CandidateHelperFunction {
        CandidateHelperFunction {
            target_vmaddr: 0x1004_c27a0,
            observed_call_sites: 5,
            anchor_names: vec!["reset_display", "message_collation_set"],
            function_start_vmaddr: Some(0x1004_c27a0),
            next_function_start_vmaddr: Some(0x1004_c2940),
            function_file_offset: Some(0x4c27a0),
            function_byte_len: Some(0x1a0),
            rip_relative_string_xrefs: Vec::new(),
            relative_calls: Vec::new(),
            register_moves: vec![FunctionRegisterMove {
                destination_register: "rbx".to_owned(),
                source_register: "rdi".to_owned(),
                instruction_file_offset: 0x4c27b1,
                instruction_vmaddr: 0x1004_c27b1,
                opcode_bytes: vec![0x48, 0x89, 0xfb],
            }],
            memory_accesses: vec![
                FunctionMemoryAccess {
                    access_kind: FunctionMemoryAccessKind::Read,
                    argument_index: Some(1),
                    base_register: "rdi".to_owned(),
                    value_register: "rdx".to_owned(),
                    displacement: 0x0c,
                    width_bits: 32,
                    instruction_file_offset: 0x4c27b8,
                    instruction_vmaddr: 0x1004_c27b8,
                    opcode_bytes: vec![0x8b, 0x57, 0x0c],
                },
                FunctionMemoryAccess {
                    access_kind: FunctionMemoryAccessKind::Read,
                    argument_index: Some(2),
                    base_register: "rsi".to_owned(),
                    value_register: "r12".to_owned(),
                    displacement: 0x08,
                    width_bits: 64,
                    instruction_file_offset: 0x4c27c7,
                    instruction_vmaddr: 0x1004_c27c7,
                    opcode_bytes: vec![0x4c, 0x8b, 0x66, 0x08],
                },
            ],
        }
    }

    #[test]
    fn hook_probe_rejects_missing_required_anchors() {
        let bytes = synthetic_macho_with_segment(CPU_TYPE_X86_64_LE, b"set_event_counter\0");

        let probe = MacOsHookProbe::from_bytes(&bytes);

        assert_eq!(probe.architecture, ProcessArchitecture::X86_64);
        assert!(!probe.all_required_command_anchors_present());
        assert_eq!(
            probe.verdict(),
            MacOsHookProbeVerdict::MissingRequiredAnchors
        );
    }

    #[test]
    fn hook_probe_rejects_non_x86_64_macho_for_in_process_runtime() {
        let bytes = synthetic_macho_with_segment(
            CPU_TYPE_ARM64_LE,
            b"set_event_counter\0console_command\0reset_display\0message_collation_set\0disable_shortcuts\0call_object_shortcut\0",
        );

        let probe = MacOsHookProbe::from_bytes(&bytes);

        assert_eq!(probe.architecture, ProcessArchitecture::Arm64);
        assert_eq!(probe.verdict(), MacOsHookProbeVerdict::WrongArchitecture);
    }

    #[test]
    fn macos_runtime_ready_marker_records_mod_and_plugin_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.log");
        let runtime = MacOsRuntime::new("mods/AGO_V3", path.clone());

        runtime.write_ready_marker().unwrap();

        let log = read_log(&path);
        assert!(log.contains("runtime_ready name=m2tweop-macos"));
        assert!(log.contains("target=x86_64-apple-darwin"));
        assert!(log.contains("mod=mods/AGO_V3"));
        assert!(log.contains("plugin=mods/AGO_V3/eopData/eopScripts"));
        assert!(log.contains("backend=macos-feral"));
    }

    #[test]
    fn macos_runtime_ready_marker_records_dry_run_hook_mode_without_live_patching() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.log");
        let hook_report = dir.path().join("hook-report.txt");
        let runtime = MacOsRuntime::new("mods/AGO_V3", path.clone());

        runtime
            .write_ready_marker_with_hook_config(&MacOsRuntimeHookConfig::dry_run(
                hook_report.clone(),
            ))
            .unwrap();

        let log = read_log(&path);
        assert!(log.contains("hook_runtime mode=dry-run"));
        assert!(log.contains("status=ready_for_batched_launcher_check"));
        assert!(log.contains("live_patching=false"));
        assert!(log.contains("no_memory_patched=true"));
        assert!(log.contains(&format!("report={}", hook_report.display())));
        assert!(log.contains("command_shim=0x"));
        assert!(log.contains("console_shim=0x"));
    }

    #[test]
    fn macos_runtime_ready_marker_records_runtime_check_mode_without_game_launch_or_patching() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.log");
        let hook_report = dir.path().join("hook-report.txt");
        let runtime = MacOsRuntime::new("mods/AGO_V3", path.clone());

        runtime
            .write_ready_marker_with_hook_config(&MacOsRuntimeHookConfig::runtime_check(
                hook_report,
                None::<PathBuf>,
            ))
            .unwrap();

        let log = read_log(&path);
        assert!(log.contains("hook_runtime mode=runtime-check"));
        assert!(log.contains("status=address_mapping_check_requested"));
        assert!(log.contains("live_patching=false"));
        assert!(log.contains("no_memory_patched=true"));
        assert!(log.contains("hook_address_mapping status=missing_game_binary"));
        assert!(log.contains("no_memory_patched=true"));
    }

    #[test]
    fn macos_runtime_check_records_script_readiness_skip_when_image_not_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.log");
        let hook_report = dir.path().join("hook-report.txt");
        let game_bin = dir.path().join("Medieval II Total War");
        std::fs::write(&game_bin, patchable_helper_macho_with_script_handler_body()).unwrap();
        let runtime = MacOsRuntime::new("mods/AGO_V3", path.clone());

        runtime
            .write_ready_marker_with_hook_config(&MacOsRuntimeHookConfig::runtime_check(
                hook_report,
                Some(game_bin.clone()),
            ))
            .unwrap();

        let log = read_log(&path);
        assert!(log.contains("hook_runtime mode=runtime-check"));
        assert!(log.contains(&format!(
            "hook_script_command_readiness command=set_event_counter status=skipped reason=image_not_loaded path={} no_memory_patched=true",
            game_bin.display()
        )));
        assert!(log.contains("no_memory_patched=true"));
    }

    #[test]
    fn macos_runtime_ready_marker_records_live_noop_restore_gate_without_game_binary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.log");
        let hook_report = dir.path().join("hook-report.txt");
        let runtime = MacOsRuntime::new("mods/AGO_V3", path.clone());

        runtime
            .write_ready_marker_with_hook_config(&MacOsRuntimeHookConfig::live_noop_restore_check(
                hook_report,
                None::<PathBuf>,
            ))
            .unwrap();

        let log = read_log(&path);
        assert!(log.contains("hook_runtime mode=live-noop-restore-check"));
        assert!(log.contains("status=live_noop_restore_requested"));
        assert!(log.contains("live_patching=true"));
        assert!(log.contains("no_memory_patched=false"));
        assert!(log.contains("hook_address_mapping status=missing_game_binary"));
        assert!(log.contains("hook_live_noop status=skipped reason=missing_game_binary"));
    }

    #[test]
    fn macos_runtime_ready_marker_records_live_data_seam_noop_gate_without_game_binary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.log");
        let hook_report = dir.path().join("hook-report.txt");
        let runtime = MacOsRuntime::new("mods/AGO_V3", path.clone());

        runtime
            .write_ready_marker_with_hook_config(
                &MacOsRuntimeHookConfig::live_data_seam_noop_restore_check(
                    hook_report,
                    None::<PathBuf>,
                ),
            )
            .unwrap();

        let log = read_log(&path);
        assert!(log.contains("hook_runtime mode=live-data-seam-noop-restore-check"));
        assert!(log.contains("status=live_data_seam_noop_restore_requested"));
        assert!(log.contains("live_patching=false"));
        assert!(log.contains("live_data_writes=true"));
        assert!(log.contains("no_memory_patched=false"));
        assert!(log.contains("hook_catalog_data_noop status=skipped reason=missing_game_binary"));
        assert!(log.contains("hook_address_mapping status=missing_game_binary"));
    }

    #[test]
    fn macos_runtime_ready_marker_records_live_script_command_smoke_gate_without_game_binary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.log");
        let hook_report = dir.path().join("hook-report.txt");
        let runtime = MacOsRuntime::new("mods/AGO_V3", path.clone());

        runtime
            .write_ready_marker_with_hook_config(
                &MacOsRuntimeHookConfig::live_script_command_smoke_check(
                    hook_report,
                    None::<PathBuf>,
                ),
            )
            .unwrap();

        let log = read_log(&path);
        assert!(log.contains("hook_runtime mode=live-script-command-smoke-check"));
        assert!(log.contains("status=live_script_command_smoke_requested"));
        assert!(log.contains("live_patching=false"));
        assert!(log.contains("live_data_writes=false"));
        assert!(log.contains("live_script_command_calls=true"));
        assert!(log.contains("no_memory_patched=false"));
        assert!(log.contains("hook_script_command_smoke status=skipped reason=missing_game_binary"));
        assert!(log.contains("hook_address_mapping status=missing_game_binary"));
    }

    #[test]
    fn macos_runtime_hook_config_accepts_custom_live_script_command_smoke_request() {
        let game_bin = PathBuf::from("/tmp/Medieval II Total War");
        let request =
            MacOsScriptCommandDiagnosticRequest::script_command("send_character_off_map", "Rufus");
        let config = MacOsRuntimeHookConfig::live_script_command_smoke_check_with_request(
            "/tmp/report.txt",
            Some(game_bin.clone()),
            request.clone(),
        );

        assert_eq!(
            config.mode(),
            MacOsRuntimeHookMode::LiveScriptCommandSmokeCheck
        );
        assert_eq!(config.script_command_request(), &request);
        assert_eq!(
            config.script_command_request().lua_path(),
            "M2TWEOP.scriptCommand"
        );
        assert_eq!(
            config.script_command_request().command_name(),
            "send_character_off_map"
        );
        assert_eq!(config.script_command_request().args(), "Rufus");
        assert_eq!(config.game_binary_path(), Some(game_bin.as_path()));
    }

    #[test]
    fn macos_runtime_hook_config_parses_script_command_smoke_request_from_env_shape() {
        let game_bin = PathBuf::from("/tmp/Medieval II Total War");
        let config = MacOsRuntimeHookConfig::from_mode_report_game_binary_and_script_command(
            Some("live-script-command-smoke-check"),
            Some(PathBuf::from("/tmp/report.txt")),
            Some(game_bin.clone()),
            Some("send_character_off_map".to_owned()),
            Some("Rufus".to_owned()),
        );

        assert_eq!(
            config.mode(),
            MacOsRuntimeHookMode::LiveScriptCommandSmokeCheck
        );
        assert_eq!(
            config.script_command_request().lua_path(),
            "M2TWEOP.scriptCommand"
        );
        assert_eq!(
            config.script_command_request().command_name(),
            "send_character_off_map"
        );
        assert_eq!(config.script_command_request().args(), "Rufus");
        assert_eq!(config.game_binary_path(), Some(game_bin.as_path()));
    }

    #[test]
    fn macos_runtime_ready_marker_records_custom_script_command_smoke_without_game_binary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.log");
        let hook_report = dir.path().join("hook-report.txt");
        let runtime = MacOsRuntime::new("mods/AGO_V3", path.clone());

        runtime
            .write_ready_marker_with_hook_config(
                &MacOsRuntimeHookConfig::live_script_command_smoke_check_with_request(
                    hook_report,
                    None::<PathBuf>,
                    MacOsScriptCommandDiagnosticRequest::script_command(
                        "send_character_off_map",
                        "Rufus",
                    ),
                ),
            )
            .unwrap();

        let log = read_log(&path);
        assert!(log.contains("hook_runtime mode=live-script-command-smoke-check"));
        assert!(log.contains("script_lua_path=M2TWEOP.scriptCommand"));
        assert!(log.contains("script_command=send_character_off_map"));
        assert!(log.contains("script_args=Rufus"));
        assert!(log.contains(
            "hook_script_command_smoke status=skipped reason=missing_game_binary command=send_character_off_map args=Rufus"
        ));
        assert!(log.contains("hook_address_mapping status=missing_game_binary"));
    }

    #[test]
    fn script_command_execution_policy_allows_one_shot_diagnostic_only_once() {
        let mut policy = FeralScriptCommandInvocationExecutionPolicy::one_shot_diagnostic();
        let decision = policy.evaluate();

        assert_eq!(
            decision.status,
            FeralScriptCommandInvocationExecutionDecisionStatus::ReadyForOneShotDiagnostic
        );
        assert!(decision.native_call_allowed);
        assert!(decision.unresolved_live_requirements.contains(
            &"prove source-faithful object/allocation cleanup before repeated invocations"
        ));

        policy.record_successful_invocation();
        let repeated = policy.evaluate();

        assert_eq!(
            repeated.status,
            FeralScriptCommandInvocationExecutionDecisionStatus::RepeatedDiagnosticRefused
        );
        assert!(!repeated.native_call_allowed);
    }

    #[test]
    fn script_command_playable_execution_policy_requires_dispatch_and_cleanup_contracts() {
        let unproven = FeralScriptCommandInvocationExecutionPolicy::playable_backend(
            FeralScriptCommandDispatchContract::CurrentThreadDiagnosticOnly,
            FeralScriptCommandCleanupContract::UpstreamSharedPtrDropOnly,
        );

        let dispatch_decision = unproven.evaluate();
        assert_eq!(
            dispatch_decision.status,
            FeralScriptCommandInvocationExecutionDecisionStatus::GameThreadDispatchUnproven
        );
        assert!(!dispatch_decision.native_call_allowed);

        let missing_cleanup = FeralScriptCommandInvocationExecutionPolicy::playable_backend(
            FeralScriptCommandDispatchContract::GameThreadDispatchProven,
            FeralScriptCommandCleanupContract::UpstreamSharedPtrDropOnly,
        );

        let cleanup_decision = missing_cleanup.evaluate();
        assert_eq!(
            cleanup_decision.status,
            FeralScriptCommandInvocationExecutionDecisionStatus::SourceFaithfulCleanupUnproven
        );
        assert!(!cleanup_decision.native_call_allowed);
    }

    #[test]
    fn macos_runtime_hook_config_refuses_live_mode() {
        let config = MacOsRuntimeHookConfig::from_mode_and_report(Some("live"), None::<PathBuf>);

        assert_eq!(config.mode(), MacOsRuntimeHookMode::LiveRequestedRefused);
        assert_eq!(config.status_token(), "live_requested_refused");
        assert!(!config.live_patching_enabled());
        assert!(config.no_memory_patched());
    }

    #[test]
    fn macos_runtime_hook_config_accepts_live_data_seam_noop_restore_gate() {
        let game_bin = PathBuf::from("/tmp/Medieval II Total War");
        let config = MacOsRuntimeHookConfig::from_mode_report_and_game_binary(
            Some("live-data-seam-noop-restore-check"),
            None::<PathBuf>,
            Some(game_bin.clone()),
        );

        assert_eq!(
            config.mode(),
            MacOsRuntimeHookMode::LiveDataSeamNoopRestoreCheck
        );
        assert_eq!(config.mode_token(), "live-data-seam-noop-restore-check");
        assert_eq!(
            config.status_token(),
            "live_data_seam_noop_restore_requested"
        );
        assert!(!config.live_patching_enabled());
        assert!(config.live_data_writes_enabled());
        assert!(!config.no_memory_patched());
        assert_eq!(config.game_binary_path(), Some(game_bin.as_path()));
    }

    #[test]
    fn macos_runtime_hook_config_accepts_live_script_command_smoke_gate() {
        let game_bin = PathBuf::from("/tmp/Medieval II Total War");
        let config = MacOsRuntimeHookConfig::from_mode_report_and_game_binary(
            Some("live-script-command-smoke-check"),
            None::<PathBuf>,
            Some(game_bin.clone()),
        );

        assert_eq!(
            config.mode(),
            MacOsRuntimeHookMode::LiveScriptCommandSmokeCheck
        );
        assert_eq!(config.mode_token(), "live-script-command-smoke-check");
        assert_eq!(config.status_token(), "live_script_command_smoke_requested");
        assert!(!config.live_patching_enabled());
        assert!(!config.live_data_writes_enabled());
        assert!(config.live_script_command_calls_enabled());
        assert!(!config.no_memory_patched());
        assert_eq!(config.game_binary_path(), Some(game_bin.as_path()));
    }

    #[test]
    fn macos_runtime_hook_config_accepts_live_noop_restore_gate() {
        let game_bin = PathBuf::from("/tmp/Medieval II Total War");
        let config = MacOsRuntimeHookConfig::from_mode_report_and_game_binary(
            Some("live-noop-restore-check"),
            None::<PathBuf>,
            Some(game_bin.clone()),
        );

        assert_eq!(config.mode(), MacOsRuntimeHookMode::LiveNoopRestoreCheck);
        assert_eq!(config.status_token(), "live_noop_restore_requested");
        assert!(config.live_patching_enabled());
        assert!(!config.no_memory_patched());
        assert_eq!(config.game_binary_path(), Some(game_bin.as_path()));
    }

    #[test]
    fn macos_runtime_hook_config_accepts_runtime_check_game_binary_from_env_shape() {
        let game_bin = PathBuf::from("/tmp/Medieval II Total War");
        let config = MacOsRuntimeHookConfig::from_mode_report_and_game_binary(
            Some("runtime-check"),
            None::<PathBuf>,
            Some(game_bin.clone()),
        );

        assert_eq!(config.mode(), MacOsRuntimeHookMode::RuntimeCheck);
        assert_eq!(config.status_token(), "address_mapping_check_requested");
        assert_eq!(config.game_binary_path(), Some(game_bin.as_path()));
    }

    #[test]
    fn macos_backend_logs_script_command_attempt_without_claiming_hook() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.log");
        let mut runtime = MacOsRuntime::new("mods/AGO_V3", path.clone());

        let result = runtime.runtime_mut().call(
            "M2TWEOP.scriptCommand",
            &["send_character_off_map".into(), "Rufus".into()],
        );

        assert!(matches!(
            result,
            Err(m2tweop_rs::EopError::NativeHookRequired { .. })
        ));
        let log = read_log(&path);
        assert!(log.contains("native_hook_required backend=macos-feral"));
        assert!(log.contains("hook=scriptCommand"));
        assert!(log.contains("command=send_character_off_map"));
        assert!(log.contains("args=Rufus"));
    }

    #[test]
    fn macos_backend_script_command_diagnostic_mode_is_disabled_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.log");
        let backend = MacOsFeralBackend::new(path);

        assert_eq!(
            backend.script_command_backend_mode(),
            &MacOsScriptCommandBackendMode::Disabled
        );
    }

    #[test]
    fn macos_backend_script_command_diagnostic_mode_skips_missing_game_binary() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("runtime.log");
        let game_bin = dir.path().join("missing-medieval2");
        let mut backend = MacOsFeralBackend::new(log_path.clone())
            .with_script_command_backend_mode(
                MacOsScriptCommandBackendMode::CurrentProcessDiagnostic {
                    game_binary_path: game_bin.clone(),
                },
            );

        let result = backend.script_command("set_event_counter", "CounterName 25");

        assert!(matches!(result, Err(GameBackendError::NativeHookRequired)));
        let log = read_log(&log_path);
        assert!(log.contains(
            "script_command_backend mode=current-process-diagnostic command=set_event_counter args=CounterName 25"
        ));
        assert!(log.contains("script_command_backend status=skipped reason=missing_game_binary"));
        assert!(log.contains(&format!("path={}", game_bin.display())));
        assert!(!log.contains("native_called=true"));
    }

    #[test]
    fn macos_backend_script_command_diagnostic_mode_skips_unloaded_game_image() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("runtime.log");
        let game_bin = dir.path().join("Medieval II Total War");
        std::fs::write(&game_bin, patchable_helper_macho_with_script_handler_body()).unwrap();
        let mut backend = MacOsFeralBackend::new(log_path.clone())
            .with_script_command_backend_mode(
                MacOsScriptCommandBackendMode::CurrentProcessDiagnostic {
                    game_binary_path: game_bin.clone(),
                },
            );

        let result = backend.script_command("set_event_counter", "CounterName 25");

        assert!(matches!(result, Err(GameBackendError::NativeHookRequired)));
        let log = read_log(&log_path);
        assert!(log.contains(
            "script_command_backend mode=current-process-diagnostic command=set_event_counter args=CounterName 25"
        ));
        assert!(log.contains("script_command_backend status=skipped reason=image_not_loaded"));
        assert!(log.contains(&format!("path={}", game_bin.display())));
        assert!(!log.contains("native_called=true"));
    }

    #[test]
    fn macos_backend_loaded_image_diagnostic_executes_ready_plan_through_executor() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("runtime.log");
        let game_bin = dir.path().join("Medieval II Total War");
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_macho_with_script_handler_body();
        let slide = 0x2222_0000_i64;
        let live_registry = 0x7000_1000_u64;
        let entries = 0x7000_2000_u64;
        let target_name = 0x7000_3000_u64;
        let expected_class_pointer = 0x101c_7e19c + slide as u64;
        let mut memory = script_registry_memory_for_tests(
            live_registry,
            entries,
            &[(
                target_name,
                expected_class_pointer,
                0x1001_0d670 + slide as u64,
            )],
            &[(target_name, "set_event_counter")],
        );
        insert_registration_context_class_pointer_for_tests(
            &mut memory,
            slide,
            expected_class_pointer,
        );
        memory.insert(
            0x103a_230a8 + slide as u64,
            live_registry.to_le_bytes().to_vec(),
        );
        let executor_called = std::cell::Cell::new(false);
        let mut execution_policy =
            FeralScriptCommandInvocationExecutionPolicy::one_shot_diagnostic();

        let result = run_loaded_script_command_backend_diagnostic_with_probe(
            LoadedScriptCommandBackendDiagnostic {
                log_path: &log_path,
                command: "set_event_counter",
                args: "CounterName 25",
                image_path: &game_bin,
                probe: &probe,
                bytes: &bytes,
                image_vmaddr_slide: slide,
            },
            &mut execution_policy,
            |vmaddr, len| {
                read_mock_live_memory(&memory, vmaddr, len).or_else(|| Some(vec![0x42; len]))
            },
            |readiness, reserved_plan| {
                executor_called.set(true);
                assert_eq!(
                    readiness.status,
                    FeralScriptCommandCurrentProcessReadinessStatus::ReadyForCurrentProcessGuardedInvocation
                );
                assert!(readiness.matches_reserved_invocation_plan(&reserved_plan));
                Ok(FeralScriptCommandGuardedInvocationReport {
                    status: FeralScriptCommandGuardedInvocationReportStatus::ObjectMethodInvoked,
                    command_name: readiness.command_name.clone(),
                    allocations_written: 4,
                    total_written_bytes: 153,
                    object_vmaddr: Some(0x0600_0213_0d20),
                })
            },
        );

        assert!(result.is_ok());
        assert!(executor_called.get());
        let log = read_log(&log_path);
        assert!(log.contains("script_command_backend status=executed"));
        assert!(log.contains("command=set_event_counter"));
        assert!(log.contains("allocations_written=4"));
        assert!(log.contains("policy_status=ReadyForOneShotDiagnostic"));
        assert_eq!(execution_policy.successful_invocations, 1);
        assert!(log.contains("native_called=true"));
        assert!(log.contains("no_code_patched=true"));
    }

    #[test]
    fn macos_backend_loaded_image_diagnostic_refuses_repeated_one_shot_before_executor() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("runtime.log");
        let game_bin = dir.path().join("Medieval II Total War");
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_macho_with_script_handler_body();
        let mut execution_policy =
            FeralScriptCommandInvocationExecutionPolicy::one_shot_diagnostic();
        execution_policy.record_successful_invocation();
        let executor_called = std::cell::Cell::new(false);

        let result = run_loaded_script_command_backend_diagnostic_with_probe(
            LoadedScriptCommandBackendDiagnostic {
                log_path: &log_path,
                command: "set_event_counter",
                args: "CounterName 25",
                image_path: &game_bin,
                probe: &probe,
                bytes: &bytes,
                image_vmaddr_slide: 0x2222_0000,
            },
            &mut execution_policy,
            |_vmaddr, len| Some(vec![0x42; len]),
            |_readiness, _reserved_plan| {
                executor_called.set(true);
                Ok(FeralScriptCommandGuardedInvocationReport {
                    status: FeralScriptCommandGuardedInvocationReportStatus::ObjectMethodInvoked,
                    command_name: "set_event_counter".to_owned(),
                    allocations_written: 0,
                    total_written_bytes: 0,
                    object_vmaddr: None,
                })
            },
        );

        assert!(matches!(result, Err(GameBackendError::NativeHookRequired)));
        assert!(!executor_called.get());
        assert_eq!(execution_policy.successful_invocations, 1);
        let log = read_log(&log_path);
        assert!(log.contains("policy_status=RepeatedDiagnosticRefused"));
        assert!(
            log.contains("script_command_backend status=skipped reason=execution_policy_refused")
        );
        assert!(log.contains("native_called=false"));
        assert!(!log.contains("status=executed"));
    }

    #[test]
    fn macos_backend_loaded_image_diagnostic_refuses_not_ready_plan_before_executor() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("runtime.log");
        let game_bin = dir.path().join("Medieval II Total War");
        let probe = focused_probe_with_helpers(
            vec![
                relative_call_with_command_registration_evidence_with_context(0x1002_bf6b0),
                relative_call_with_console_table_evidence_with_strings(0x1004_c27a0),
            ],
            vec![
                candidate_command_registration_helper(),
                candidate_console_table_helper(),
            ],
        );
        let bytes = patchable_helper_macho_with_script_handler_body();
        let executor_called = std::cell::Cell::new(false);
        let mut execution_policy =
            FeralScriptCommandInvocationExecutionPolicy::one_shot_diagnostic();

        let result = run_loaded_script_command_backend_diagnostic_with_probe(
            LoadedScriptCommandBackendDiagnostic {
                log_path: &log_path,
                command: "set_event_counter",
                args: "CounterName 25",
                image_path: &game_bin,
                probe: &probe,
                bytes: &bytes,
                image_vmaddr_slide: 0,
            },
            &mut execution_policy,
            |_vmaddr, len| Some(vec![0x42; len]),
            |_readiness, _reserved_plan| {
                executor_called.set(true);
                Ok(FeralScriptCommandGuardedInvocationReport {
                    status: FeralScriptCommandGuardedInvocationReportStatus::ObjectMethodInvoked,
                    command_name: "set_event_counter".to_owned(),
                    allocations_written: 0,
                    total_written_bytes: 0,
                    object_vmaddr: None,
                })
            },
        );

        assert!(matches!(result, Err(GameBackendError::NativeHookRequired)));
        assert!(!executor_called.get());
        let log = read_log(&log_path);
        assert!(log.contains("script_command_backend status=skipped reason=readiness_not_ready"));
        assert!(log.contains("native_called=false"));
        assert!(!log.contains("status=executed"));
    }

    #[test]
    fn macos_backend_logs_console_command_attempt_without_claiming_hook() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.log");
        let mut runtime = MacOsRuntime::new("mods/AGO_V3", path.clone());

        let result = runtime
            .runtime_mut()
            .call("M2TWEOP.callConsole", &["reset_display".into()]);

        assert!(matches!(
            result,
            Err(m2tweop_rs::EopError::NativeHookRequired { .. })
        ));
        let log = read_log(&path);
        assert!(log.contains("native_hook_required backend=macos-feral"));
        assert!(log.contains("hook=callConsole"));
        assert!(log.contains("command=reset_display"));
        assert!(log.contains("args="));
    }
}
