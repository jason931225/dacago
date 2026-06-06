use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::path::{Path, PathBuf};

use m2tweop_macos::{
    CallArgumentSetup, CallArgumentXref, CallTableEntryCandidate, CandidateHelperFunction,
    FeralCatalogDataSeamPlan, FeralCatalogDataSeamTarget, FeralConsoleCommandTableEntry,
    FeralDispatchDataLayoutPlan, FeralDryRunPatchPlan, FeralFunctionPatchPlan,
    FeralFunctionPatchProtection, FeralFunctionTrampolinePlan, FeralHelperArgumentRole,
    FeralHelperSignature, FeralHelperSignatureEvidence, FeralInlinePatchProtectionPlan,
    FeralNativeApiDispatchRoute, FeralNativeCallAbiPlan, FeralNativeCommandCatalog,
    FeralNativeHookPlan, FeralScriptCommandObjectFactoryAbi, FeralScriptCommandRegistration,
    FeralScriptCommandRegistryAbiPlan, FeralScriptParserInputAbi, FeralScriptParserPathAbi,
    FeralScriptParserUnicodeStringAbi, FeralTrampolinePlan, FunctionMemoryAccess,
    FunctionRegisterMove, FunctionRelativeCall, FunctionStringXref, HookAnchor, MacOsHookProbe,
    MacOsHookProbeVerdict, RipRelativeInstruction, StagedCallStringXref,
};

fn main() {
    let Some(path) = binary_path_from_args() else {
        eprintln!("usage: m2tw-macos-probe <path-to-Medieval II Total War Mach-O>");
        std::process::exit(2);
    };

    match std::fs::read(&path) {
        Ok(bytes) => {
            let probe = MacOsHookProbe::from_bytes(&bytes);
            print_report(&path, &bytes, &probe);
            if probe.verdict() == MacOsHookProbeVerdict::WrongArchitecture {
                std::process::exit(3);
            }
            if probe.verdict() == MacOsHookProbeVerdict::MissingRequiredAnchors {
                std::process::exit(4);
            }
        }
        Err(error) => {
            eprintln!("probe failed for {}: {error}", path.display());
            std::process::exit(1);
        }
    }
}

fn binary_path_from_args() -> Option<PathBuf> {
    env::args_os().nth(1).map(PathBuf::from)
}

fn print_report(path: &Path, bytes: &[u8], probe: &MacOsHookProbe) {
    println!("M2TW macOS hook probe");
    println!("binary: {}", path.display());
    println!("architecture: {:?}", probe.architecture);
    println!(
        "required command anchors: {}/{}",
        probe.required_present_count(),
        probe.required_command_anchors.len()
    );
    print_anchors("required", &probe.required_command_anchors);
    print_anchors("optional", &probe.optional_command_anchors);
    println!(
        "structural hook anchors: {}/{}",
        probe.structural_present_count(),
        probe.structural_hook_anchors.len()
    );
    print_anchors("structural", &probe.structural_hook_anchors);
    print_call_target_groups(probe);
    print_candidate_helper_functions(&probe.candidate_helper_functions);
    print_native_hook_plan(&probe.feral_native_hook_plan());
    print_dry_run_patch_plan(&probe.feral_dry_run_patch_plan(bytes));
    print_inline_patch_protection_plan(&probe.feral_inline_patch_protection_plan(bytes));
    print_native_command_catalog(&probe.feral_native_command_catalog());
    print_catalog_data_seam_plan(&probe.feral_catalog_data_seam_plan(bytes));
    print_dispatch_data_layout_plan(&probe.feral_dispatch_data_layout_plan(bytes));
    print_native_call_abi_plan(&probe.feral_native_call_abi_plan(bytes));
    print_script_command_object_factory_abi(
        &probe.feral_script_command_object_factory_abi(bytes, "set_event_counter"),
    );
    print_script_parser_input_abi(&probe.feral_script_parser_input_abi(bytes, "set_event_counter"));
    print_script_parser_path_abi(&probe.feral_script_parser_path_abi(bytes, "set_event_counter"));
    print_script_parser_unicode_string_abi(
        &probe.feral_script_parser_unicode_string_abi(bytes, "set_event_counter"),
    );
    print_script_command_registry_abi(
        &probe.feral_script_command_registry_abi(bytes, "set_event_counter"),
    );
    print_trampoline_plan(&probe.feral_trampoline_plan(bytes));
    println!(
        "script command anchor set: {}",
        probe.has_script_command_anchor_set()
    );
    println!(
        "console command anchor set: {}",
        probe.has_console_command_anchor_set()
    );
    println!("verdict: {:?}", probe.verdict());
}

fn print_native_hook_plan(plan: &FeralNativeHookPlan) {
    println!(
        "native hook plan: status={:?} helper_signatures={}",
        plan.status,
        plan.helper_signatures.len()
    );
    for signature in &plan.helper_signatures {
        print_helper_signature(signature);
    }
}

fn print_dry_run_patch_plan(plan: &FeralDryRunPatchPlan) {
    println!(
        "dry-run patch plan: status={:?} function_patches={}",
        plan.status,
        plan.function_patches.len()
    );
    for patch in &plan.function_patches {
        print_function_patch_plan(patch);
    }
}

fn print_function_patch_plan(patch: &FeralFunctionPatchPlan) {
    println!(
        "  function_patch: target={} kind={:?} file_offset={} overwrite_len={} relocated_instructions={} encoding={:?}",
        hex_u64(Some(patch.target_vmaddr)),
        patch.helper_kind,
        hex_usize(Some(patch.function_file_offset)),
        patch.overwrite_len,
        patch.relocated_instruction_count,
        patch.patch_encoding
    );
}

fn print_inline_patch_protection_plan(plan: &FeralInlinePatchProtectionPlan) {
    println!(
        "inline patch protection plan: status={:?} function_targets={}",
        plan.status,
        plan.function_targets.len()
    );
    for target in &plan.function_targets {
        print_function_patch_protection(target);
    }
}

fn print_function_patch_protection(target: &FeralFunctionPatchProtection) {
    println!(
        "  inline_patch_protection: target={} kind={:?} segment={} maxprot={} initprot={} status={:?}",
        hex_u64(Some(target.target_vmaddr)),
        target.helper_kind,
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
    );
}

fn print_native_command_catalog(catalog: &FeralNativeCommandCatalog) {
    println!(
        "native command catalog: status={:?} script_commands={} console_commands={}",
        catalog.status,
        catalog.script_commands.len(),
        catalog.console_commands.len()
    );
    for registration in &catalog.script_commands {
        print_script_command_registration(registration);
    }
    for entry in &catalog.console_commands {
        print_console_command_table_entry(entry);
    }
}

fn print_script_command_registration(registration: &FeralScriptCommandRegistration) {
    println!(
        "  script_command: name={} helper_target={} call_site={} registration_context={} handler={}",
        registration.command_name,
        hex_u64(Some(registration.helper_target_vmaddr)),
        hex_u64(Some(registration.call_site_vmaddr)),
        hex_u64(registration.registration_context_vmaddr),
        hex_u64(Some(registration.handler_vmaddr))
    );
}

fn print_console_command_table_entry(entry: &FeralConsoleCommandTableEntry) {
    println!(
        "  console_command: name={} helper_target={} call_site={} table_base={} section={} name_field={} description_field={} description={} immediate_fields={} register_fields={}",
        entry.command_name,
        hex_u64(Some(entry.helper_target_vmaddr)),
        hex_u64(Some(entry.call_site_vmaddr)),
        hex_u64(Some(entry.table_base_vmaddr)),
        entry.table_section,
        hex_u64(entry.name_field_offset),
        hex_u64(entry.description_field_offset),
        entry.description.as_deref().unwrap_or("-"),
        entry.immediate_fields.len(),
        entry.register_fields.len()
    );
}

fn print_catalog_data_seam_plan(plan: &FeralCatalogDataSeamPlan) {
    println!(
        "catalog data seam plan: status={:?} targets={}",
        plan.status,
        plan.targets.len()
    );
    for target in &plan.targets {
        print_catalog_data_seam_target(target);
    }
}

fn print_catalog_data_seam_target(target: &FeralCatalogDataSeamTarget) {
    println!(
        "  catalog_data_seam: command={} kind={:?} static_vmaddr={} segment={} maxprot={} initprot={} status={:?}",
        target.command_name,
        target.kind,
        hex_u64(Some(target.static_vmaddr)),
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
    );
}

fn print_dispatch_data_layout_plan(plan: &FeralDispatchDataLayoutPlan) {
    println!(
        "dispatch data layout plan: status={:?} source_contracts={} script_commands={} console_commands={}",
        plan.status,
        plan.source_contracts.len(),
        plan.script_commands.len(),
        plan.console_commands.len()
    );
    for contract in &plan.source_contracts {
        println!(
            "  eop_native_contract: lua_path={} backend_method={} native_kind={:?} source={}",
            contract.lua_path,
            contract.backend_method,
            contract.native_entrypoint_kind,
            contract.upstream_source
        );
    }
    for layout in &plan.script_commands {
        println!(
            "  script_dispatch_layout: status={:?} command={} helper_target={} call_site={} registration_context={} context_segment={} context_writable={} handler={} contracts={}",
            layout.status,
            layout.command_name,
            hex_u64(Some(layout.helper_target_vmaddr)),
            hex_u64(Some(layout.call_site_vmaddr)),
            hex_u64(layout.registration_context_vmaddr),
            layout
                .registration_context_segment
                .as_deref()
                .unwrap_or("<missing>"),
            layout.registration_context_writable,
            hex_u64(Some(layout.handler_vmaddr)),
            layout.source_contract_lua_paths.join(",")
        );
    }
    for layout in &plan.console_commands {
        println!(
            "  console_dispatch_layout: status={:?} command={} helper_target={} call_site={} table_base={} section={} table_writable={} name_field={} description_field={} immediate_fields={:?} register_fields={:?} contracts={}",
            layout.status,
            layout.command_name,
            hex_u64(Some(layout.helper_target_vmaddr)),
            hex_u64(Some(layout.call_site_vmaddr)),
            hex_u64(Some(layout.table_base_vmaddr)),
            layout.table_section,
            layout.table_base_writable,
            hex_u64(layout.name_field_offset),
            hex_u64(layout.description_field_offset),
            layout.immediate_field_offsets,
            layout.register_field_offsets,
            layout.source_contract_lua_paths.join(",")
        );
    }
    print_native_api_dispatch_route(
        &plan.route_native_api_call("M2TWEOP.callConsole", "reset_display"),
    );
    print_native_api_dispatch_route(
        &plan.route_native_api_call("M2TWEOP.setScriptCounter", "set_event_counter"),
    );
}

fn print_native_api_dispatch_route(route: &FeralNativeApiDispatchRoute) {
    println!(
        "  native_api_route: status={:?} lua_path={} command={} native_kind={} static_data={} handler={} helper={} source={}",
        route.status,
        route.lua_path,
        route.command_name,
        route
            .native_entrypoint_kind
            .map(|kind| format!("{kind:?}"))
            .unwrap_or_else(|| "<none>".to_owned()),
        hex_u64(route.static_data_vmaddr),
        hex_u64(route.handler_vmaddr),
        hex_u64(route.helper_target_vmaddr),
        route.source_upstream.unwrap_or("<missing>")
    );
}

fn print_native_call_abi_plan(plan: &FeralNativeCallAbiPlan) {
    println!(
        "native call ABI plan: status={:?} script_handlers={} console_status={:?}",
        plan.status,
        plan.script_handlers.len(),
        plan.console_dispatcher.status
    );
    for handler in &plan.script_handlers {
        println!(
            "  script_handler_abi: status={:?} command={} handler={} file_offset={} scan_len={} parser_arg={} saved_in={} relative_calls={} contracts={}",
            handler.status,
            handler.command_name,
            hex_u64(Some(handler.handler_vmaddr)),
            hex_usize(handler.function_file_offset),
            handler
                .function_scan_len
                .map(|len| len.to_string())
                .unwrap_or_else(|| "<missing>".to_owned()),
            handler
                .parser_argument_register
                .as_deref()
                .unwrap_or("<missing>"),
            handler
                .parser_argument_saved_register
                .as_deref()
                .unwrap_or("<missing>"),
            handler.relative_call_count,
            handler.source_contract_lua_paths.join(",")
        );
    }
    println!(
        "  console_dispatcher_abi: status={:?} registration_helper={} argument_reads={} relative_calls={} evidence={}",
        plan.console_dispatcher.status,
        hex_u64(plan.console_dispatcher.registration_helper_vmaddr),
        plan.console_dispatcher.registration_helper_argument_reads,
        plan.console_dispatcher.registration_helper_relative_call_count,
        plan.console_dispatcher.evidence
    );
}

fn print_script_command_object_factory_abi(plan: &FeralScriptCommandObjectFactoryAbi) {
    println!(
        "script command object factory ABI: status={:?} command={} handler={} allocation_size={} allocation_helper={} object_register={} constructor_helper={} vtable_field={} parsed_value_field={} return_register={} contracts={}",
        plan.status,
        plan.command_name,
        hex_u64(plan.handler_vmaddr),
        plan.allocation_size_bytes
            .map(|size| format!("0x{size:x}"))
            .unwrap_or_else(|| "<missing>".to_owned()),
        hex_u64(plan.allocation_helper_vmaddr),
        plan.object_register.as_deref().unwrap_or("<missing>"),
        hex_u64(plan.constructor_helper_vmaddr),
        plan.vtable_field_offset
            .map(|offset| format!("0x{offset:x}"))
            .unwrap_or_else(|| "<missing>".to_owned()),
        plan.parsed_value_field_offset
            .map(|offset| format!("0x{offset:x}"))
            .unwrap_or_else(|| "<missing>".to_owned()),
        plan.return_register.as_deref().unwrap_or("<missing>"),
        plan.source_contract_lua_paths.join(",")
    );
}

fn print_script_parser_input_abi(plan: &FeralScriptParserInputAbi) {
    println!(
        "script parser input ABI: status={:?} command={} size=0x{:x} text=0x{:x} byte_size=0x{:x} end=0x{:x} unicode=0x{:x} curr_read=0x{:x} curr_line=0x{:x} line=0x{:x} class=0x{:x} observed_offsets={:?} unresolved={}",
        plan.status,
        plan.command_name,
        plan.projected_size_bytes,
        plan.text_buffer_offset,
        plan.byte_size_offset,
        plan.end_string_offset,
        plan.unicode_pointer_pointer_offset,
        plan.current_read_offset,
        plan.current_line_offset,
        plan.line_number_offset,
        plan.class_pointer_offset,
        plan.observed_access_offsets,
        plan.unresolved_runtime_fields.join(",")
    );
}

fn print_script_parser_path_abi(plan: &FeralScriptParserPathAbi) {
    println!(
        "script parser path ABI: status={:?} command={} constructor_helper={} script_path_helper={} object_path_assign_helper={} unicode_offset=0x{:x} object_path_field={} unresolved={}",
        plan.status,
        plan.command_name,
        hex_u64(plan.constructor_helper_vmaddr),
        hex_u64(plan.script_path_helper_vmaddr),
        hex_u64(plan.object_path_assign_helper_vmaddr),
        plan.unicode_pointer_pointer_offset,
        plan.object_script_path_field_offset
            .map(|offset| format!("0x{offset:x}"))
            .unwrap_or_else(|| "<missing>".to_owned()),
        plan.unresolved_live_requirements.join(",")
    );
}

fn print_script_parser_unicode_string_abi(plan: &FeralScriptParserUnicodeStringAbi) {
    println!(
        "script parser unicode string ABI: status={:?} command={} script_path_helper={} unicode_offset=0x{:x} length_helper={} buffer_helper={} path_helper_calls={} unresolved={}",
        plan.status,
        plan.command_name,
        hex_u64(plan.script_path_helper_vmaddr),
        plan.unicode_pointer_pointer_offset,
        hex_u64(plan.length_helper_vmaddr),
        hex_u64(plan.buffer_helper_vmaddr),
        plan.path_helper_relative_call_count,
        plan.unresolved_live_requirements.join(",")
    );
}

fn print_script_command_registry_abi(plan: &FeralScriptCommandRegistryAbiPlan) {
    println!(
        "script command registry ABI: status={:?} command={} helper={} global_registry={} header_alloc={} entries_alloc={} entry_capacity={} entry_stride={} insert_helper={} registration_context={} handler_factory={} parser_class_offset=0x{:x} unresolved={}",
        plan.status,
        plan.command_name,
        hex_u64(plan.helper_target_vmaddr),
        hex_u64(plan.global_registry_pointer_vmaddr),
        plan.registry_header_allocation_size
            .map(|size| format!("0x{size:x}"))
            .unwrap_or_else(|| "<missing>".to_owned()),
        plan.registry_entries_allocation_size
            .map(|size| format!("0x{size:x}"))
            .unwrap_or_else(|| "<missing>".to_owned()),
        plan.initial_entry_capacity
            .map(|capacity| capacity.to_string())
            .unwrap_or_else(|| "<missing>".to_owned()),
        plan.entry_stride_bytes
            .map(|stride| format!("0x{stride:x}"))
            .unwrap_or_else(|| "<missing>".to_owned()),
        hex_u64(plan.registration_insert_helper_vmaddr),
        hex_u64(plan.registration_context_vmaddr),
        hex_u64(plan.handler_factory_vmaddr),
        plan.parser_class_pointer_offset,
        plan.unresolved_live_requirements.join(",")
    );
}

fn print_trampoline_plan(plan: &FeralTrampolinePlan) {
    println!(
        "trampoline plan: status={:?} function_trampolines={}",
        plan.status,
        plan.function_trampolines.len()
    );
    for trampoline in &plan.function_trampolines {
        print_function_trampoline_plan(trampoline);
    }
}

fn print_function_trampoline_plan(trampoline: &FeralFunctionTrampolinePlan) {
    println!(
        "  function_trampoline: target={} kind={:?} file_offset={} overwrite_len={} relocated_instructions={} return={} trampoline_len={} page_aligned_size={} protections={:?}",
        hex_u64(Some(trampoline.target_vmaddr)),
        trampoline.helper_kind,
        hex_usize(Some(trampoline.function_file_offset)),
        trampoline.overwrite_len,
        trampoline.relocated_instruction_count,
        hex_u64(Some(trampoline.return_vmaddr)),
        trampoline.trampoline_bytes.len(),
        trampoline.allocation.page_aligned_size,
        trampoline.allocation.protection_sequence
    );
}

fn print_helper_signature(signature: &FeralHelperSignature) {
    println!(
        "  hook_signature: target={} kind={:?} confidence={:?} observed_call_sites={} arguments={} evidence={}",
        hex_u64(Some(signature.target_vmaddr)),
        signature.kind,
        signature.confidence,
        signature.observed_call_sites,
        signature.arguments.len(),
        signature.evidence.len()
    );
    for argument in &signature.arguments {
        print_helper_argument(argument);
    }
    for evidence in &signature.evidence {
        print_helper_signature_evidence(evidence);
    }
}

fn print_helper_argument(argument: &FeralHelperArgumentRole) {
    println!(
        "    hook_argument: index={} register={} role={:?}",
        argument.argument_index, argument.register, argument.role
    );
}

fn print_helper_signature_evidence(evidence: &FeralHelperSignatureEvidence) {
    println!("    hook_evidence: {evidence:?}");
}

fn print_call_target_groups(probe: &MacOsHookProbe) {
    let mut groups = BTreeMap::<u64, (usize, BTreeSet<&str>)>::new();
    for anchor in probe
        .required_command_anchors
        .iter()
        .chain(probe.optional_command_anchors.iter())
        .chain(probe.structural_hook_anchors.iter())
    {
        for xref in &anchor.rip_relative_xrefs {
            for call in &xref.nearby_relative_calls {
                let (count, anchors) = groups.entry(call.target_vmaddr).or_default();
                *count += 1;
                anchors.insert(anchor.name);
            }
        }
    }

    if groups.is_empty() {
        println!("nearby call target groups: 0");
        return;
    }

    println!("nearby call target groups: {}", groups.len());
    for (target, (count, anchors)) in groups {
        println!(
            "  call_target: target={} hits={} anchors={}",
            hex_u64(Some(target)),
            count,
            anchors.into_iter().collect::<Vec<_>>().join(",")
        );
    }
}

fn print_candidate_helper_functions(helpers: &[CandidateHelperFunction]) {
    if helpers.is_empty() {
        println!("candidate helper functions: 0");
        return;
    }

    println!("candidate helper functions: {}", helpers.len());
    for helper in helpers {
        println!(
            "  helper: target={} hits={} anchors={} function_start={} next_function_start={} file_offset={} byte_len={} string_xrefs={} relative_calls={} register_moves={} memory_accesses={}",
            hex_u64(Some(helper.target_vmaddr)),
            helper.observed_call_sites,
            helper.anchor_names.join(","),
            hex_u64(helper.function_start_vmaddr),
            hex_u64(helper.next_function_start_vmaddr),
            hex_usize(helper.function_file_offset),
            hex_usize(helper.function_byte_len),
            helper.rip_relative_string_xrefs.len(),
            helper.relative_calls.len(),
            helper.register_moves.len(),
            helper.memory_accesses.len()
        );
        for xref in &helper.rip_relative_string_xrefs {
            print_function_string_xref(xref);
        }
        for call in &helper.relative_calls {
            print_function_relative_call(call);
        }
        for register_move in &helper.register_moves {
            print_function_register_move(register_move);
        }
        for access in &helper.memory_accesses {
            print_function_memory_access(access);
        }
    }
}

fn print_function_string_xref(xref: &FunctionStringXref) {
    println!(
        "    helper_string_xref: section={} displacement_file_offset={} displacement_vmaddr={} instruction={} target_file_offset={} target_vmaddr={} target_section={} preview={}",
        xref.source_section,
        hex_usize(Some(xref.displacement_file_offset)),
        hex_u64(Some(xref.displacement_vmaddr)),
        format_instruction(xref.instruction.as_ref()),
        hex_usize(Some(xref.target_file_offset)),
        hex_u64(Some(xref.target_vmaddr)),
        xref.target_section,
        xref.target_preview
    );
}

fn print_function_relative_call(call: &FunctionRelativeCall) {
    println!(
        "    helper_call: site={} target={} target_function_start={} target_next_function_start={} offset_from_function_start={}",
        hex_usize(Some(call.call_file_offset)),
        hex_u64(Some(call.target_vmaddr)),
        hex_u64(call.target_function_start_vmaddr),
        hex_u64(call.target_next_function_start_vmaddr),
        hex_u64(call.offset_from_function_start)
    );
}

fn print_function_register_move(register_move: &FunctionRegisterMove) {
    println!(
        "    helper_register_move: dest={} source={} instruction_file_offset={} instruction_vmaddr={} opcode={}",
        register_move.destination_register,
        register_move.source_register,
        hex_usize(Some(register_move.instruction_file_offset)),
        hex_u64(Some(register_move.instruction_vmaddr)),
        hex_bytes(&register_move.opcode_bytes)
    );
}

fn print_function_memory_access(access: &FunctionMemoryAccess) {
    println!(
        "    helper_memory_access: kind={:?} arg_index={} base={} value={} displacement={} width_bits={} instruction_file_offset={} instruction_vmaddr={} opcode={}",
        access.access_kind,
        access
            .argument_index
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".to_owned()),
        access.base_register,
        access.value_register,
        access.displacement,
        access.width_bits,
        hex_usize(Some(access.instruction_file_offset)),
        hex_u64(Some(access.instruction_vmaddr)),
        hex_bytes(&access.opcode_bytes)
    );
}

fn print_anchors(label: &str, anchors: &[HookAnchor]) {
    for anchor in anchors {
        println!(
            "  {label}: {}={} file_offset={} unslid_vmaddr={} rip_xrefs={}",
            anchor.name,
            anchor.present,
            hex_usize(anchor.file_offset),
            hex_u64(anchor.unslid_vmaddr),
            anchor.rip_relative_xrefs.len()
        );
        for xref in &anchor.rip_relative_xrefs {
            println!(
                "    xref: section={} displacement_file_offset={} displacement_vmaddr={} instruction={} function_start={} next_function_start={} offset_from_function_start={} nearby_calls={}",
                xref.source_section,
                hex_usize(Some(xref.displacement_file_offset)),
                hex_u64(Some(xref.displacement_vmaddr)),
                format_instruction(xref.instruction.as_ref()),
                hex_u64(xref.function_start_vmaddr),
                hex_u64(xref.next_function_start_vmaddr),
                hex_u64(xref.offset_from_function_start),
                xref.nearby_relative_calls.len()
            );
            for call in &xref.nearby_relative_calls {
                println!(
                    "      call: site={} target={} target_function_start={} target_next_function_start={} offset_from_xref={} direct_args={} arg_setups={} staged_strings={}",
                    hex_usize(Some(call.call_file_offset)),
                    hex_u64(Some(call.target_vmaddr)),
                    hex_u64(call.target_function_start_vmaddr),
                    hex_u64(call.target_next_function_start_vmaddr),
                    hex_u64(call.offset_from_xref_instruction_start),
                    call.direct_argument_xrefs.len(),
                    call.argument_setups.len(),
                    call.staged_string_xrefs.len()
                );
                for argument in &call.direct_argument_xrefs {
                    print_call_argument_xref(argument);
                }
                for setup in &call.argument_setups {
                    print_call_argument_setup(setup);
                }
                for staged in &call.staged_string_xrefs {
                    print_staged_call_string_xref(staged);
                }
                if let Some(table_entry) = &call.table_entry_candidate {
                    print_call_table_entry_candidate(table_entry);
                }
            }
        }
    }
}

fn print_call_argument_xref(argument: &CallArgumentXref) {
    println!(
        "        direct_arg: index={} register={} section={} displacement_file_offset={} displacement_vmaddr={} instruction={} target_file_offset={} target_vmaddr={} target_section={} preview={}",
        argument.argument_index,
        argument.register,
        argument.source_section,
        hex_usize(Some(argument.displacement_file_offset)),
        hex_u64(Some(argument.displacement_vmaddr)),
        format_instruction(argument.instruction.as_ref()),
        hex_usize(Some(argument.target_file_offset)),
        hex_u64(Some(argument.target_vmaddr)),
        argument.target_section,
        argument.target_preview
    );
}

fn print_call_argument_setup(setup: &CallArgumentSetup) {
    println!(
        "        arg_setup: index={} register={} kind={:?} source_register={} section={} instruction_file_offset={} instruction_vmaddr={} opcode={} target_file_offset={} target_vmaddr={} target_section={} preview={}",
        setup.argument_index,
        setup.register,
        setup.source_kind,
        setup.source_register.as_deref().unwrap_or("-"),
        setup.source_section,
        hex_usize(Some(setup.instruction_file_offset)),
        hex_u64(Some(setup.instruction_vmaddr)),
        hex_bytes(&setup.opcode_bytes),
        hex_usize(setup.target_file_offset),
        hex_u64(setup.target_vmaddr),
        setup.target_section.as_deref().unwrap_or("-"),
        setup.target_preview.as_deref().unwrap_or("-")
    );
}

fn print_staged_call_string_xref(staged: &StagedCallStringXref) {
    println!(
        "        staged_string: register={} section={} load_displacement_file_offset={} load_displacement_vmaddr={} load_instruction={} target_file_offset={} target_vmaddr={} target_section={} preview={} store_displacement_file_offset={} store_displacement_vmaddr={} store_instruction={} store_target_file_offset={} store_target_vmaddr={} store_target_section={}",
        staged.register,
        staged.source_section,
        hex_usize(Some(staged.load_displacement_file_offset)),
        hex_u64(Some(staged.load_displacement_vmaddr)),
        format_instruction(staged.load_instruction.as_ref()),
        hex_usize(Some(staged.target_file_offset)),
        hex_u64(Some(staged.target_vmaddr)),
        staged.target_section,
        staged.target_preview,
        hex_usize(Some(staged.store_displacement_file_offset)),
        hex_u64(Some(staged.store_displacement_vmaddr)),
        format_instruction(staged.store_instruction.as_ref()),
        hex_usize(Some(staged.store_target_file_offset)),
        hex_u64(Some(staged.store_target_vmaddr)),
        staged.store_target_section
    );
}

fn print_call_table_entry_candidate(table_entry: &CallTableEntryCandidate) {
    println!(
        "        table_entry: helper_target={} base_file_offset={} base_vmaddr={} section={} string_fields={} immediate_fields={} register_fields={}",
        hex_u64(Some(table_entry.helper_target_vmaddr)),
        hex_usize(Some(table_entry.entry_base_file_offset)),
        hex_u64(Some(table_entry.entry_base_vmaddr)),
        table_entry.entry_section,
        table_entry.string_fields.len(),
        table_entry.immediate_fields.len(),
        table_entry.register_fields.len()
    );
    for field in &table_entry.string_fields {
        println!(
            "          table_string: field_offset={} source_file_offset={} source_vmaddr={} string_file_offset={} string_vmaddr={} string_section={} preview={}",
            hex_u64(Some(field.field_offset)),
            hex_usize(Some(field.source_file_offset)),
            hex_u64(Some(field.source_vmaddr)),
            hex_usize(Some(field.string_file_offset)),
            hex_u64(Some(field.string_vmaddr)),
            field.string_section,
            field.preview
        );
    }
    for field in &table_entry.immediate_fields {
        println!(
            "          table_immediate: field_offset={} store_file_offset={} store_vmaddr={} value_i32={}",
            hex_u64(Some(field.field_offset)),
            hex_usize(Some(field.store_file_offset)),
            hex_u64(Some(field.store_vmaddr)),
            field.value_i32
        );
    }
    for field in &table_entry.register_fields {
        println!(
            "          table_register: field_offset={} store_file_offset={} store_vmaddr={} register={} constant_i64={}",
            hex_u64(Some(field.field_offset)),
            hex_usize(Some(field.store_file_offset)),
            hex_u64(Some(field.store_vmaddr)),
            field.register,
            field
                .constant_i64
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".to_owned())
        );
    }
}

fn format_instruction(instruction: Option<&RipRelativeInstruction>) -> String {
    let Some(instruction) = instruction else {
        return "-".to_owned();
    };
    format!(
        "{:?}:start={}:len={}:reg={}:opcode={}",
        instruction.kind,
        hex_usize(Some(instruction.start_file_offset)),
        instruction.length,
        instruction.reg_operand.as_deref().unwrap_or("-"),
        hex_bytes(&instruction.opcode_bytes)
    )
}

fn hex_usize(value: Option<usize>) -> String {
    value
        .map(|value| format!("0x{value:x}"))
        .unwrap_or_else(|| "-".to_owned())
}

fn hex_u64(value: Option<u64>) -> String {
    value
        .map(|value| format!("0x{value:x}"))
        .unwrap_or_else(|| "-".to_owned())
}

fn hex_bytes(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join("")
}

#[cfg(test)]
mod tests {
    use m2tweop_macos::MacOsHookProbeVerdict;

    #[test]
    fn verdict_exit_mapping_keeps_ready_non_error() {
        let verdict = MacOsHookProbeVerdict::ReadyForAddressMapping;
        assert_eq!(format!("{verdict:?}"), "ReadyForAddressMapping");
    }
}
