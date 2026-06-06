use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

const MAX_TEXT_BYTES: u64 = 16 * 1024 * 1024;
const DEFAULT_MAX_EXAMPLES: usize = 4;

#[derive(Parser, Debug)]
#[command(
    author,
    version,
    about = "Generate AGO/EOP API contract manifests for a native Rust implementation"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Audit a mod tree and produce an EOP Rust contract manifest.
    Audit {
        /// Path to the extracted mod directory, e.g. .../Medieval2Data/mods/AGO_V3.
        mod_dir: PathBuf,
        /// Optional local checkout of https://github.com/EOP-Labs/M2TWEOP-library.
        #[arg(long)]
        eop_source: Option<PathBuf>,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
        /// Maximum examples retained per API/function finding.
        #[arg(long, default_value_t = DEFAULT_MAX_EXAMPLES)]
        max_examples: usize,
    },
}

#[derive(Debug, Serialize, Deserialize)]
struct AuditReport {
    mod_dir: String,
    eop_source_dir: Option<String>,
    configs: ConfigSummary,
    windows_artifacts: Vec<FileFinding>,
    lua: LuaSummary,
    data_markers: Vec<FileFinding>,
    source: Option<SourceSummary>,
    source_matches: Option<SourceMatchSummary>,
    verdict: Verdict,
    recommendations: Vec<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ConfigSummary {
    ui: BTreeMap<String, Value>,
    game: BTreeMap<String, Value>,
    use_m2tweop: Option<bool>,
    block_launch_without_eop: Option<bool>,
    mod_cfg_file: Option<String>,
    hide_launcher: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Ord, PartialOrd)]
struct FileFinding {
    path: String,
    kind: String,
    detail: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct LuaSummary {
    files_scanned: usize,
    api_uses: Vec<ApiUse>,
    namespace_counts: BTreeMap<String, usize>,
    hard_blocker_hits: Vec<ApiUse>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ApiUse {
    namespace: String,
    function: String,
    count: usize,
    category: ApiCategory,
    examples: Vec<Example>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Example {
    path: String,
    line: usize,
    text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ApiCategory {
    EngineLimitPatch,
    EngineMemoryAccess,
    CustomDataModel,
    CampaignRuntime,
    BattleRuntime,
    UiOverlay,
    ModelRendering,
    SoundRuntime,
    Utility,
    Unknown,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SourceSummary {
    root: String,
    commit: Option<String>,
    markers: Vec<SourceMarker>,
    lua_exports: Vec<SourceExport>,
    port_risk: PortRisk,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SourceMarker {
    marker: String,
    count: usize,
    examples: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SourceExport {
    file: String,
    table_or_type: String,
    lua_path: String,
    name: String,
    params: Vec<ParamSpec>,
    returns: Vec<ReturnSpec>,
    line: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ParamSpec {
    lua_type: String,
    name: String,
    description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ReturnSpec {
    lua_type: String,
    description: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SourceMatchSummary {
    matched_api_uses: usize,
    unmatched_api_uses: usize,
    matches: Vec<ApiSourceMatch>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ApiSourceMatch {
    namespace: String,
    function: String,
    source_lua_path: String,
    count: usize,
    category: ApiCategory,
    export_files: Vec<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PortRisk {
    windows_api_markers: usize,
    direct3d_markers: usize,
    dll_loader_markers: usize,
    hook_markers: usize,
    assembly_markers: usize,
    visual_studio_build: bool,
    risk_level: String,
    summary: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct Verdict {
    level: VerdictLevel,
    summary: String,
    blockers: Vec<String>,
    next_port_slices: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum VerdictLevel {
    PatchableDataOnly,
    NeedsLuaShim,
    NeedsNativeRustEop,
    BlockedUntilNativeHooks,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Audit {
            mod_dir,
            eop_source,
            json,
            max_examples,
        } => {
            let report = audit(&mod_dir, eop_source.as_deref(), max_examples)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_human_report(&report);
            }
        }
    }
    Ok(())
}

fn audit(mod_dir: &Path, eop_source: Option<&Path>, max_examples: usize) -> Result<AuditReport> {
    if !mod_dir.is_dir() {
        anyhow::bail!(
            "mod directory does not exist or is not a directory: {}",
            mod_dir.display()
        );
    }

    let configs = scan_configs(mod_dir)?;
    let windows_artifacts = scan_windows_artifacts(mod_dir)?;
    let lua = scan_lua(mod_dir, max_examples)?;
    let data_markers = scan_data_markers(mod_dir)?;
    let source = match eop_source {
        Some(path) => Some(scan_source(path, max_examples)?),
        None => None,
    };
    let source_matches = source
        .as_ref()
        .map(|source| match_lua_uses_to_source(&lua, source, max_examples));
    let verdict = build_verdict(&configs, &windows_artifacts, &lua, source.as_ref());
    let recommendations = build_recommendations(&verdict, &lua, source.as_ref());

    Ok(AuditReport {
        mod_dir: mod_dir.display().to_string(),
        eop_source_dir: eop_source.map(|p| p.display().to_string()),
        configs,
        windows_artifacts,
        lua,
        data_markers,
        source,
        source_matches,
        verdict,
        recommendations,
    })
}

fn scan_configs(mod_dir: &Path) -> Result<ConfigSummary> {
    let ui_path = mod_dir.join("eopData/config/uiCfg.json");
    let game_path = mod_dir.join("eopData/config/gameCfg.json");
    let ui = read_json_object(&ui_path)?;
    let game = read_json_object(&game_path)?;

    Ok(ConfigSummary {
        use_m2tweop: get_bool(&ui, "useM2TWEOP"),
        block_launch_without_eop: get_bool(&game, "isBlockLaunchWithoutEop"),
        mod_cfg_file: get_string(&ui, "modCfgFile"),
        hide_launcher: get_bool(&ui, "hideLauncher"),
        ui,
        game,
    })
}

fn read_json_object(path: &Path) -> Result<BTreeMap<String, Value>> {
    if !path.exists() {
        return Ok(BTreeMap::new());
    }
    let text =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    let value: Value = serde_json::from_str(&text)
        .with_context(|| format!("failed to parse json {}", path.display()))?;
    Ok(value
        .as_object()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .collect())
}

fn get_bool(map: &BTreeMap<String, Value>, key: &str) -> Option<bool> {
    map.get(key).and_then(Value::as_bool)
}

fn get_string(map: &BTreeMap<String, Value>, key: &str) -> Option<String> {
    map.get(key).and_then(Value::as_str).map(ToOwned::to_owned)
}

fn scan_windows_artifacts(mod_dir: &Path) -> Result<Vec<FileFinding>> {
    let mut findings = Vec::new();
    for entry in WalkDir::new(mod_dir)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let Some(ext) = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
        else {
            continue;
        };
        let kind = match ext.as_str() {
            "exe" => "windows_executable",
            "dll" => "windows_dynamic_library",
            "bat" | "cmd" => "windows_command_script",
            "pdb" => "windows_debug_symbols",
            _ => continue,
        };
        findings.push(FileFinding {
            path: rel_path(mod_dir, path),
            kind: kind.to_owned(),
            detail: "not loadable by the native macOS/Feral process".to_owned(),
        });
    }
    findings.sort();
    Ok(findings)
}

fn scan_data_markers(mod_dir: &Path) -> Result<Vec<FileFinding>> {
    let marker_paths = [
        (
            "eopData",
            "eop_runtime_directory",
            "contains EOP config/scripts/resources",
        ),
        (
            "data/unit_models/battle_models.modeldb",
            "modeldb",
            "battle model database may depend on EOP-expanded limits",
        ),
        (
            "data/unit_models/from_modeldb",
            "modeldb_generated",
            "generated modeldb companion directory",
        ),
        (
            "data/descr_geography_new.db",
            "geography_db",
            "geography database often regenerated for engine-side constraints",
        ),
        (
            "data/vegetation.db",
            "vegetation_db",
            "vegetation database often regenerated for engine-side constraints",
        ),
        (
            "data/export_descr_unit.txt",
            "edu",
            "unit definitions; checked for EOP-only markers",
        ),
        (
            "data/export_descr_buildings.txt",
            "edb",
            "building definitions; checked for EOP building extensions",
        ),
    ];

    let mut findings = Vec::new();
    for (rel, kind, detail) in marker_paths {
        let path = mod_dir.join(rel);
        if path.exists() {
            findings.push(FileFinding {
                path: rel.to_owned(),
                kind: kind.to_owned(),
                detail: detail.to_owned(),
            });
        }
    }

    let edu = mod_dir.join("data/export_descr_unit.txt");
    if edu.exists() {
        let text = read_text_limited(&edu)?;
        let count = text.matches("eopOnlyType").count();
        findings.push(FileFinding {
            path: "data/export_descr_unit.txt".to_owned(),
            kind: "eop_only_unit_markers".to_owned(),
            detail: format!("eopOnlyType occurrences: {count}"),
        });
    }

    Ok(findings)
}

fn scan_lua(mod_dir: &Path, max_examples: usize) -> Result<LuaSummary> {
    let lua_root = mod_dir.join("eopData/eopScripts");
    let mut summary = LuaSummary::default();
    if !lua_root.exists() {
        return Ok(summary);
    }

    let api_re = Regex::new(
        r"\b(M2TWEOP(?:DU|Sounds|FBX|3dObjects)?(?:\.[A-Za-z_][A-Za-z0-9_]*)*|M2TW(?:\.[A-Za-z_][A-Za-z0-9_]*)*|EOP_[A-Za-z0-9_]+(?:\.[A-Za-z_][A-Za-z0-9_]*)*)\s*[\.:]\s*([A-Za-z_][A-Za-z0-9_]*)",
    )?;
    let require_re = Regex::new(r#"\brequire\s*\(?\s*[\"']([^\"']+)[\"']"#)?;
    let mut uses: BTreeMap<(String, String), ApiUse> = BTreeMap::new();

    for entry in WalkDir::new(&lua_root)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
    {
        if !entry.file_type().is_file()
            || entry.path().extension().and_then(|e| e.to_str()) != Some("lua")
        {
            continue;
        }
        summary.files_scanned += 1;
        let rel = rel_path(mod_dir, entry.path());
        let text = read_text_limited(entry.path())?;
        for (line_index, line) in text.lines().enumerate() {
            for caps in api_re.captures_iter(line) {
                let namespace = caps[1].to_owned();
                let function = caps[2].to_owned();
                add_api_use(
                    &mut uses,
                    namespace,
                    function,
                    &rel,
                    line_index + 1,
                    line,
                    max_examples,
                );
            }
            for caps in require_re.captures_iter(line) {
                let module = caps[1].to_owned();
                if module.contains("EOP") || module.contains("eop") || module == "unicode" {
                    add_api_use(
                        &mut uses,
                        "require".to_owned(),
                        module,
                        &rel,
                        line_index + 1,
                        line,
                        max_examples,
                    );
                }
            }
        }
    }

    let mut api_uses: Vec<ApiUse> = uses.into_values().collect();
    api_uses.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.namespace.cmp(&b.namespace))
            .then_with(|| a.function.cmp(&b.function))
    });
    for api in &api_uses {
        *summary
            .namespace_counts
            .entry(api.namespace.clone())
            .or_insert(0) += api.count;
    }
    summary.hard_blocker_hits = api_uses
        .iter()
        .filter(|api| is_hard_blocker(&api.category))
        .cloned()
        .collect();
    summary.api_uses = api_uses;
    Ok(summary)
}

fn add_api_use(
    uses: &mut BTreeMap<(String, String), ApiUse>,
    namespace: String,
    function: String,
    rel: &str,
    line: usize,
    text: &str,
    max_examples: usize,
) {
    let key = (namespace.clone(), function.clone());
    let entry = uses.entry(key).or_insert_with(|| ApiUse {
        category: categorize_api(&namespace, &function),
        namespace,
        function,
        count: 0,
        examples: Vec::new(),
    });
    entry.count += 1;
    if entry.examples.len() < max_examples {
        entry.examples.push(Example {
            path: rel.to_owned(),
            line,
            text: text.trim().chars().take(220).collect(),
        });
    }
}

fn categorize_api(namespace: &str, function: &str) -> ApiCategory {
    let f = function.to_ascii_lowercase();
    let ns = namespace.to_ascii_lowercase();

    if matches!(
        function,
        "setAncillariesLimit"
            | "setMaxBgSize"
            | "setReligionsLimit"
            | "setBuildingChainLimit"
            | "setGuildCooldown"
            | "unlockGameConsoleCommands"
    ) {
        ApiCategory::EngineLimitPatch
    } else if ns.contains("du")
        || function.contains("Edu")
        || function.contains("EopEdu")
        || namespace.starts_with("EOP_")
    {
        ApiCategory::CustomDataModel
    } else if ns.contains("campaign")
        || f.contains("campaign")
        || f.contains("faction")
        || f.contains("settlement")
        || f.contains("character")
        || f.contains("army")
        || f.contains("rebel")
        || f.contains("religion")
    {
        ApiCategory::CampaignRuntime
    } else if f.contains("battle") || f.contains("unit") {
        ApiCategory::BattleRuntime
    } else if f.contains("ui")
        || f.contains("window")
        || f.contains("imgui")
        || f.contains("tooltip")
        || f.contains("font")
    {
        ApiCategory::UiOverlay
    } else if f.contains("model")
        || f.contains("cas")
        || f.contains("fbx")
        || ns.contains("fbx")
        || ns.contains("3dobjects")
    {
        ApiCategory::ModelRendering
    } else if f.contains("sound") || ns.contains("sound") {
        ApiCategory::SoundRuntime
    } else if namespace == "M2TWEOP" || namespace == "M2TW" {
        ApiCategory::EngineMemoryAccess
    } else if namespace == "require" {
        ApiCategory::Utility
    } else {
        ApiCategory::Unknown
    }
}

fn is_hard_blocker(category: &ApiCategory) -> bool {
    matches!(
        category,
        ApiCategory::EngineLimitPatch
            | ApiCategory::EngineMemoryAccess
            | ApiCategory::CustomDataModel
            | ApiCategory::CampaignRuntime
            | ApiCategory::BattleRuntime
            | ApiCategory::ModelRendering
            | ApiCategory::UiOverlay
    )
}

fn scan_source(source_dir: &Path, max_examples: usize) -> Result<SourceSummary> {
    if !source_dir.is_dir() {
        anyhow::bail!(
            "EOP source directory does not exist: {}",
            source_dir.display()
        );
    }
    let marker_defs = [
        ("windows.h", "windows_api"),
        ("LoadLibraryA", "dll_loader"),
        ("GetProcAddress", "dll_loader"),
        ("DllMain", "dll_entrypoint"),
        ("DLL_PROCESS_ATTACH", "dll_entrypoint"),
        ("IDirect3DDevice9", "direct3d9"),
        ("Direct3D", "direct3d"),
        ("MinHook", "hooking"),
        ("VirtualProtect", "hooking"),
        ("__asm", "assembly"),
        (".sln", "visual_studio_solution"),
        (".vcxproj", "visual_studio_project"),
        ("buildEOP.ps1", "powershell_build"),
    ];
    let mut marker_counts: BTreeMap<String, SourceMarker> = BTreeMap::new();
    let mut lua_exports = Vec::new();
    let export_re = Regex::new(
        r#"(?P<table>(?:tables|typeAll|types|luaType)\.[A-Za-z0-9_]+|[A-Za-z_][A-Za-z0-9_]*)\.(?:set_function|new_usertype)\s*<*[^\(]*\(\s*"(?P<name>[^"]+)""#,
    )?;
    let bare_usertype_re = Regex::new(r#"new_usertype\s*<*[^\(]*\(\s*"(?P<name>[^"]+)""#)?;
    let create_table_re = Regex::new(
        r#"(?P<table>(?:tables|typeAll|types|luaType)\.[A-Za-z0-9_]+|[A-Za-z_][A-Za-z0-9_]*)\s*=\s*luaState\.create_table\(\s*"(?P<lua>[^"]+)""#,
    )?;

    for entry in WalkDir::new(source_dir)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let rel = rel_path(source_dir, path);
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let vendor_or_generated =
            rel.starts_with("M2TWEOP Code/3rd/") || rel.starts_with("documentationGenerator/");

        if !vendor_or_generated {
            for (needle, marker) in marker_defs {
                if (needle.starts_with('.') && ext == needle.trim_start_matches('.'))
                    || file_name == needle
                {
                    add_source_marker(&mut marker_counts, marker, &rel, max_examples);
                }
            }
        }

        if !matches!(
            ext.as_str(),
            "cpp" | "h" | "hpp" | "ps1" | "sln" | "vcxproj"
        ) {
            continue;
        }
        let text = match read_text_limited(path) {
            Ok(text) => text,
            Err(_) => continue,
        };
        if !vendor_or_generated {
            for (needle, marker) in marker_defs {
                if needle.starts_with('.') {
                    continue;
                }
                if text.contains(needle) {
                    add_source_marker(&mut marker_counts, marker, &rel, max_examples);
                }
            }
        }
        if ext == "cpp" || ext == "h" || ext == "hpp" {
            let mut table_names: BTreeMap<String, String> = BTreeMap::new();
            for line in text.lines() {
                if let Some(caps) = create_table_re.captures(line) {
                    table_names.insert(caps["table"].to_owned(), caps["lua"].to_owned());
                }
            }

            let mut current_doc = Vec::<String>::new();
            let mut in_doc = false;
            let mut last_doc = Vec::<String>::new();
            for (line_index, line) in text.lines().enumerate() {
                if line.contains("/***") {
                    in_doc = true;
                    current_doc.clear();
                }
                if in_doc {
                    current_doc.push(line.to_owned());
                    if line.contains("*/") {
                        in_doc = false;
                        last_doc = current_doc.clone();
                    }
                }

                if !(line.contains("set_function") || line.contains("new_usertype")) {
                    continue;
                }
                let export = export_re.captures(line);
                let bare_usertype = bare_usertype_re.captures(line);
                if let Some(caps) = export.or(bare_usertype) {
                    let table_or_type = caps
                        .name("table")
                        .map(|m| m.as_str().to_owned())
                        .unwrap_or_else(|| "unknown".to_owned());
                    let name = caps["name"].to_owned();
                    let fallback_namespace = table_names.get(&table_or_type).cloned();
                    let contract =
                        parse_lua_contract(&last_doc, fallback_namespace.as_deref(), &name);
                    lua_exports.push(SourceExport {
                        file: rel.clone(),
                        table_or_type,
                        lua_path: contract.lua_path,
                        name,
                        params: contract.params,
                        returns: contract.returns,
                        line: line_index + 1,
                    });
                    last_doc.clear();
                }
            }
        }
    }

    lua_exports.sort_by(|a, b| a.file.cmp(&b.file).then_with(|| a.line.cmp(&b.line)));
    let markers: Vec<SourceMarker> = marker_counts.into_values().collect();
    let commit = git_commit(source_dir);
    let port_risk = source_port_risk(&markers);

    Ok(SourceSummary {
        root: source_dir.display().to_string(),
        commit,
        markers,
        lua_exports,
        port_risk,
    })
}

struct ParsedContract {
    lua_path: String,
    params: Vec<ParamSpec>,
    returns: Vec<ReturnSpec>,
}

fn parse_lua_contract(
    doc_lines: &[String],
    fallback_namespace: Option<&str>,
    fallback_name: &str,
) -> ParsedContract {
    let function_re = Regex::new(r"@function\s+([A-Za-z0-9_\.]+)").expect("valid regex");
    let param_re = Regex::new(r"@tparam\s+([^\s]+)\s+([^\s]+)\s*(.*)").expect("valid regex");
    let return_re = Regex::new(r"@treturn\s+([^\s]+)\s*(.*)").expect("valid regex");
    let mut lua_path = fallback_namespace
        .map(|namespace| format!("{namespace}.{fallback_name}"))
        .unwrap_or_else(|| fallback_name.to_owned());
    let mut params = Vec::new();
    let mut returns = Vec::new();

    for line in doc_lines {
        if let Some(caps) = function_re.captures(line) {
            lua_path = caps[1].to_owned();
        }
        if let Some(caps) = param_re.captures(line) {
            params.push(ParamSpec {
                lua_type: caps[1].to_owned(),
                name: caps[2].to_owned(),
                description: caps
                    .get(3)
                    .map(|m| m.as_str().trim().to_owned())
                    .unwrap_or_default(),
            });
        }
        if let Some(caps) = return_re.captures(line) {
            returns.push(ReturnSpec {
                lua_type: caps[1].to_owned(),
                description: caps
                    .get(2)
                    .map(|m| m.as_str().trim().to_owned())
                    .unwrap_or_default(),
            });
        }
    }

    ParsedContract {
        lua_path,
        params,
        returns,
    }
}

fn add_source_marker(
    markers: &mut BTreeMap<String, SourceMarker>,
    marker: &str,
    rel: &str,
    max_examples: usize,
) {
    let entry = markers
        .entry(marker.to_owned())
        .or_insert_with(|| SourceMarker {
            marker: marker.to_owned(),
            count: 0,
            examples: Vec::new(),
        });
    entry.count += 1;
    if entry.examples.len() < max_examples && !entry.examples.iter().any(|e| e == rel) {
        entry.examples.push(rel.to_owned());
    }
}

fn source_port_risk(markers: &[SourceMarker]) -> PortRisk {
    let count = |names: &[&str]| -> usize {
        markers
            .iter()
            .filter(|m| names.contains(&m.marker.as_str()))
            .map(|m| m.count)
            .sum()
    };
    let windows_api_markers = count(&["windows_api", "dll_entrypoint"]);
    let direct3d_markers = count(&["direct3d", "direct3d9"]);
    let dll_loader_markers = count(&["dll_loader"]);
    let hook_markers = count(&["hooking"]);
    let assembly_markers = count(&["assembly"]);
    let visual_studio_build = count(&[
        "visual_studio_solution",
        "visual_studio_project",
        "powershell_build",
    ]) > 0;
    let hard = windows_api_markers
        + direct3d_markers
        + dll_loader_markers
        + hook_markers
        + assembly_markers;
    let risk_level = if hard > 100 {
        "source_faithful_reimplementation_required"
    } else if hard > 0 {
        "native_port_required"
    } else {
        "portable_surface_possible"
    }
    .to_owned();
    let summary = if hard > 0 {
        "Upstream source is useful as a behavior reference, but it is Windows/D3D9/hook oriented and cannot be compiled as-is into the native macOS game process.".to_owned()
    } else {
        "No strong platform markers detected in the provided source tree.".to_owned()
    };
    PortRisk {
        windows_api_markers,
        direct3d_markers,
        dll_loader_markers,
        hook_markers,
        assembly_markers,
        visual_studio_build,
        risk_level,
        summary,
    }
}

fn match_lua_uses_to_source(
    lua: &LuaSummary,
    source: &SourceSummary,
    max_examples: usize,
) -> SourceMatchSummary {
    let mut by_lua_path: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for export in &source.lua_exports {
        by_lua_path
            .entry(export.lua_path.as_str())
            .or_default()
            .insert(format!(
                "{}:{} params={} returns={}",
                export.file,
                export.line,
                export.params.len(),
                export.returns.len()
            ));
    }

    let mut matches = Vec::new();
    let mut matched_api_uses = 0;
    for api in &lua.api_uses {
        let lua_path = format!("{}.{}", api.namespace, api.function);
        if let Some(files) = by_lua_path.get(lua_path.as_str()) {
            matched_api_uses += 1;
            matches.push(ApiSourceMatch {
                namespace: api.namespace.clone(),
                function: api.function.clone(),
                source_lua_path: lua_path,
                count: api.count,
                category: api.category.clone(),
                export_files: files.iter().take(max_examples).cloned().collect(),
            });
        }
    }

    matches.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.namespace.cmp(&b.namespace))
            .then_with(|| a.function.cmp(&b.function))
    });

    SourceMatchSummary {
        matched_api_uses,
        unmatched_api_uses: lua.api_uses.len().saturating_sub(matched_api_uses),
        matches,
    }
}

fn build_verdict(
    configs: &ConfigSummary,
    windows_artifacts: &[FileFinding],
    lua: &LuaSummary,
    source: Option<&SourceSummary>,
) -> Verdict {
    let mut blockers = Vec::new();
    if configs.use_m2tweop == Some(true) {
        blockers.push("AGO config enables useM2TWEOP".to_owned());
    }
    if !windows_artifacts.is_empty() {
        blockers.push(format!(
            "{} Windows artifacts found in mod tree",
            windows_artifacts.len()
        ));
    }
    if !lua.hard_blocker_hits.is_empty() {
        blockers.push(format!(
            "{} EOP API functions require native behavior or faithful shims",
            lua.hard_blocker_hits.len()
        ));
    }
    if let Some(source) = source {
        if source.port_risk.risk_level != "portable_surface_possible" {
            blockers.push(format!(
                "upstream source risk: {}",
                source.port_risk.risk_level
            ));
        }
    }

    let level = if source.is_some()
        && (!lua.hard_blocker_hits.is_empty() || configs.use_m2tweop == Some(true))
    {
        VerdictLevel::NeedsNativeRustEop
    } else if !lua.hard_blocker_hits.is_empty() {
        VerdictLevel::BlockedUntilNativeHooks
    } else if !lua.api_uses.is_empty() {
        VerdictLevel::NeedsLuaShim
    } else {
        VerdictLevel::PatchableDataOnly
    };

    let summary = match level {
        VerdictLevel::NeedsNativeRustEop => "Build a Rust EOP compatibility layer from the upstream source contract; AGO is not data-only.".to_owned(),
        VerdictLevel::BlockedUntilNativeHooks => "AGO uses EOP APIs that need native hooks, but no upstream source tree was supplied for mapping.".to_owned(),
        VerdictLevel::NeedsLuaShim => "AGO has Lua/EOP script dependencies that may be shimmed before native hooks are complete.".to_owned(),
        VerdictLevel::PatchableDataOnly => "No required EOP API surface was detected; data-only patching may be feasible.".to_owned(),
    };

    let next_port_slices = vec![
        "Define the Rust Lua API surface matching AGO's top M2TWEOP/M2TW calls.".to_owned(),
        "Separate pure Lua/data helpers from functions that need process memory or engine limit patches."
            .to_owned(),
        "Map upstream C++ exported Lua functions to Rust trait contracts and fixtures.".to_owned(),
        "Investigate Feral macOS binary hook points only after the AGO API manifest is stable."
            .to_owned(),
    ];

    Verdict {
        level,
        summary,
        blockers,
        next_port_slices,
    }
}

fn build_recommendations(
    verdict: &Verdict,
    lua: &LuaSummary,
    source: Option<&SourceSummary>,
) -> Vec<String> {
    let mut recs = Vec::new();
    recs.push("Do not attempt DLL-to-Mach-O conversion; use upstream EOP as source/contract evidence for a Rust implementation.".to_owned());
    if let Some(top) = lua.api_uses.first() {
        recs.push(format!(
            "Start with the highest-volume API group: {}.{} ({} hits, {:?}).",
            top.namespace, top.function, top.count, top.category
        ));
    }
    if let Some(source) = source {
        recs.push(format!(
            "Use {} detected upstream Lua exports to build Rust interface tests before implementing hooks.",
            source.lua_exports.len()
        ));
    }
    if verdict.level == VerdictLevel::NeedsNativeRustEop {
        recs.push("Treat Feral-native AGO as blocked until the Rust layer can satisfy required Lua APIs and any engine memory patches.".to_owned());
    }
    recs
}

fn git_commit(path: &Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(path)
        .arg("rev-parse")
        .arg("--short")
        .arg("HEAD")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn read_text_limited(path: &Path) -> Result<String> {
    let meta = fs::metadata(path).with_context(|| format!("failed to stat {}", path.display()))?;
    if meta.len() > MAX_TEXT_BYTES {
        anyhow::bail!(
            "text file too large for audit read: {} ({} bytes)",
            path.display(),
            meta.len()
        );
    }
    fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))
}

fn rel_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn print_human_report(report: &AuditReport) {
    println!("AGO/EOP Rust contract audit");
    println!("mod: {}", report.mod_dir);
    if let Some(src) = &report.eop_source_dir {
        println!("eop source: {src}");
    }
    println!();

    println!("Config:");
    println!("  useM2TWEOP: {:?}", report.configs.use_m2tweop);
    println!(
        "  isBlockLaunchWithoutEop: {:?}",
        report.configs.block_launch_without_eop
    );
    println!("  modCfgFile: {:?}", report.configs.mod_cfg_file);
    println!("  hideLauncher: {:?}", report.configs.hide_launcher);
    println!();

    println!("Lua/API usage:");
    println!("  lua files scanned: {}", report.lua.files_scanned);
    println!("  distinct API/module uses: {}", report.lua.api_uses.len());
    println!("  namespace counts:");
    for (namespace, count) in &report.lua.namespace_counts {
        println!("    {namespace}: {count}");
    }
    println!("  top API uses:");
    for api in report.lua.api_uses.iter().take(20) {
        println!(
            "    {}.{}: {} ({:?})",
            api.namespace, api.function, api.count, api.category
        );
        for ex in api.examples.iter().take(2) {
            println!("      - {}:{} {}", ex.path, ex.line, ex.text);
        }
    }
    println!();

    println!(
        "Windows artifacts in mod: {}",
        report.windows_artifacts.len()
    );
    for f in report.windows_artifacts.iter().take(20) {
        println!("  - {} [{}]", f.path, f.kind);
    }
    if report.windows_artifacts.len() > 20 {
        println!("  ... {} more", report.windows_artifacts.len() - 20);
    }
    println!();

    println!("Data markers:");
    for f in &report.data_markers {
        println!("  - {} [{}] {}", f.path, f.kind, f.detail);
    }
    println!();

    if let Some(source) = &report.source {
        println!("Upstream source markers:");
        println!("  commit: {:?}", source.commit);
        println!("  exports detected: {}", source.lua_exports.len());
        println!("  risk: {}", source.port_risk.risk_level);
        println!("  summary: {}", source.port_risk.summary);
        for marker in &source.markers {
            println!("  - {}: {}", marker.marker, marker.count);
            for ex in marker.examples.iter().take(3) {
                println!("      {ex}");
            }
        }
        println!();
    }

    if let Some(matches) = &report.source_matches {
        println!("AGO API uses matched to upstream exports:");
        println!("  matched distinct API uses: {}", matches.matched_api_uses);
        println!(
            "  unmatched distinct API uses: {}",
            matches.unmatched_api_uses
        );
        for matched in matches.matches.iter().take(20) {
            println!(
                "  - {}: {} ({:?})",
                matched.source_lua_path, matched.count, matched.category
            );
            for file in matched.export_files.iter().take(2) {
                println!("      upstream: {file}");
            }
        }
        println!();
    }

    println!("Verdict: {:?}", report.verdict.level);
    println!("  {}", report.verdict.summary);
    if !report.verdict.blockers.is_empty() {
        println!("  blockers:");
        for blocker in &report.verdict.blockers {
            println!("    - {blocker}");
        }
    }
    println!("  next port slices:");
    for slice in &report.verdict.next_port_slices {
        println!("    - {slice}");
    }
    println!();

    println!("Recommendations:");
    for rec in &report.recommendations {
        println!("  - {rec}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn extracts_lua_api_usage_and_classifies_blockers() -> Result<()> {
        let tmp = tempdir()?;
        let mod_dir = tmp.path();
        write(
            mod_dir,
            "eopData/config/uiCfg.json",
            r#"{"useM2TWEOP":true,"modCfgFile":"TATW.cfg","hideLauncher":true}"#,
        )?;
        write(
            mod_dir,
            "eopData/config/gameCfg.json",
            r#"{"isBlockLaunchWithoutEop":false}"#,
        )?;
        write(
            mod_dir,
            "eopData/eopScripts/luaPluginScript.lua",
            r#"
                M2TWEOP.setReligionsLimit(50)
                local faction = M2TW.campaign:getFactionByName("gondor")
                M2TWEOPDU.addEopEduEntryFromFile("foo")
                require("unicode")
            "#,
        )?;

        let report = audit(mod_dir, None, 2)?;

        assert_eq!(report.configs.use_m2tweop, Some(true));
        assert_eq!(report.lua.namespace_counts.get("M2TWEOP"), Some(&1));
        assert_eq!(report.lua.namespace_counts.get("M2TW.campaign"), Some(&1));
        assert_eq!(report.lua.namespace_counts.get("M2TWEOPDU"), Some(&1));
        assert!(report
            .lua
            .hard_blocker_hits
            .iter()
            .any(|api| api.namespace == "M2TWEOP" && api.function == "setReligionsLimit"));
        assert!(report
            .lua
            .api_uses
            .iter()
            .any(|api| api.namespace == "M2TW.campaign" && api.function == "getFactionByName"));
        assert_eq!(report.verdict.level, VerdictLevel::BlockedUntilNativeHooks);
        Ok(())
    }

    #[test]
    fn detects_windows_artifacts_and_data_markers() -> Result<()> {
        let tmp = tempdir()?;
        let mod_dir = tmp.path();
        write(mod_dir, "eopData/config/uiCfg.json", "{}")?;
        write(mod_dir, "eopData/config/gameCfg.json", "{}")?;
        write(mod_dir, "M2TWEOPLibrary.dll", "not a real dll")?;
        write(mod_dir, "M2TWEOP_GUI.exe", "not a real exe")?;
        write(
            mod_dir,
            "data/export_descr_unit.txt",
            "type foo\neopOnlyType yes",
        )?;
        fs::create_dir_all(mod_dir.join("eopData"))?;

        let report = audit(mod_dir, None, 2)?;

        assert_eq!(report.windows_artifacts.len(), 2);
        assert!(report
            .data_markers
            .iter()
            .any(|f| f.kind == "eop_runtime_directory"));
        assert!(report
            .data_markers
            .iter()
            .any(|f| f.kind == "eop_only_unit_markers" && f.detail.ends_with('1')));
        Ok(())
    }

    #[test]
    fn detects_upstream_source_markers_and_exports() -> Result<()> {
        let tmp = tempdir()?;
        let source = tmp.path();
        write(
            source,
            "M2TWEOP Code/d3d9/m2tweopStarter.cpp",
            r#"
            #include <windows.h>
            typedef void (*m2tweopD3DCreate)(IDirect3DDevice9*);
            auto h = LoadLibraryA("M2TWEOPLibrary.dll");
            auto f = GetProcAddress(h, "initEOP");
        "#,
        )?;
        write(
            source,
            "M2TWEOP Code/M2TWEOP library/dllmain.cpp",
            r#"
            BOOL APIENTRY DllMain(HMODULE hModule, DWORD reason, LPVOID reserved) {
                if (reason == DLL_PROCESS_ATTACH) {}
            }
            /***
            @function M2TWEOP.getModPath
            @treturn string modPath
            */
            tables.M2TWEOP = luaState.create_table("M2TWEOP");
            tables.M2TWEOP.set_function("getModPath", &gameHelpers::getModPath);
        "#,
        )?;
        write(source, "M2TWEOP Code/M2TWEOP library.sln", "solution")?;
        write(source, "M2TWEOP Code/d3d9/d3d9.vcxproj", "project")?;

        let summary = scan_source(source, 3)?;

        assert!(summary.port_risk.windows_api_markers > 0);
        assert!(summary.port_risk.direct3d_markers > 0);
        assert!(summary.port_risk.dll_loader_markers > 0);
        assert!(summary.port_risk.visual_studio_build);
        let export = summary
            .lua_exports
            .iter()
            .find(|e| e.name == "getModPath")
            .expect("getModPath export");
        assert_eq!(export.lua_path, "M2TWEOP.getModPath");
        assert_eq!(export.returns.len(), 1);
        Ok(())
    }

    #[test]
    fn source_plus_ago_eop_usage_yields_native_rust_eop_verdict() -> Result<()> {
        let tmp = tempdir()?;
        let mod_dir = tmp.path().join("mod");
        let source = tmp.path().join("src");
        fs::create_dir_all(&mod_dir)?;
        fs::create_dir_all(&source)?;
        write(
            &mod_dir,
            "eopData/config/uiCfg.json",
            r#"{"useM2TWEOP":true}"#,
        )?;
        write(&mod_dir, "eopData/config/gameCfg.json", "{}")?;
        write(
            &mod_dir,
            "eopData/eopScripts/a.lua",
            "M2TWEOP.setMaxBgSize(100)",
        )?;
        write(
            &source,
            "M2TWEOP Code/d3d9/m2tweopStarter.cpp",
            "#include <windows.h> IDirect3DDevice9* d; LoadLibraryA(\"x\");",
        )?;
        write(
            &source,
            "M2TWEOP Code/M2TWEOP library/luaPlugin.cpp",
            r#"
            tables.M2TWEOP = luaState.create_table("M2TWEOP");
            /***
            @function M2TWEOP.setMaxBgSize
            @tparam int maxBgSize max bodyguard size
            */
            tables.M2TWEOP.set_function("setMaxBgSize", &gameHelpers::setMaxBgSize);
            "#,
        )?;

        let report = audit(&mod_dir, Some(&source), 1)?;

        assert_eq!(report.verdict.level, VerdictLevel::NeedsNativeRustEop);
        let source_matches = report.source_matches.expect("source matches");
        assert_eq!(source_matches.matched_api_uses, 1);
        assert_eq!(
            source_matches.matches[0].source_lua_path,
            "M2TWEOP.setMaxBgSize"
        );
        assert!(report
            .recommendations
            .iter()
            .any(|r| r.contains("DLL-to-Mach-O")));
        Ok(())
    }

    fn write(root: &Path, rel: &str, content: &str) -> Result<()> {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, content)?;
        Ok(())
    }
}
