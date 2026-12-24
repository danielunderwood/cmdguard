mod base_sync;
mod cli;
mod command_defs;
mod command_evaluator;
mod command_parser;
mod diagnostics;
mod extractor;
mod flags;
mod hook;
mod input;
mod logging;
mod nickel_config;
mod output;
mod parser;
mod paths;
mod policy;
mod python_analyzer;
mod query;
mod resolver;
mod test_runner;
mod tokenizer;
mod urls;

use clap::Parser;
use cli::{Cli, Commands, HookTarget, LintFailOn};
use command_defs::CommandDefinitions;
use command_evaluator::{CommandEvaluator, DeferMode, EvaluationContext};
use diagnostics::{Diagnostic, Severity};
use extractor::extract_command;
use flags::expand_flags;
use input::parse_input;
use logging::init_logging;
use nickel_config::NickelConfig;
use output::{Decision, HookEvent, HookOutput};
use parser::parse_command;
use paths::detect_paths_for_cwds;
use policy::{PatternInput, PolicyEngine, PolicyInput, PythonAnalysisInput};
use resolver::{detect_project_root, resolve_command_with_cwd};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use test_runner::{load_test_file, print_results, TestRunner};
use tracing::{debug, error};

fn main() {
    let cli = Cli::parse();

    match cli.command {
        Some(Commands::Test {
            file,
            verbose,
            policy_dir,
        }) => {
            run_tests(file, verbose, policy_dir);
        }
        Some(Commands::Eval {
            command,
            cwd,
            policy_dir,
            show_input,
        }) => {
            run_eval(&command, &cwd, policy_dir, show_input);
        }
        Some(Commands::Validate { policy_dir }) => {
            run_validate(policy_dir);
        }
        Some(Commands::Lint {
            policy_dir,
            fail_on,
        }) => {
            run_lint(policy_dir, fail_on);
        }
        Some(Commands::AnalyzePython { code }) => {
            run_analyze_python(&code);
        }
        Some(Commands::Query {
            lang,
            query,
            query_file,
            code,
            file,
        }) => {
            run_query(&lang, query, query_file, code, file);
        }
        Some(Commands::Version) => {
            println!("cmdguard {}", env!("CARGO_PKG_VERSION"));
        }
        Some(Commands::Hook { action }) => match action {
            cli::HookAction::Run {
                policy_dir,
                target,
                with_project,
            } => run_hook(policy_dir, target, with_project),
            other => hook::run(other),
        },
        Some(Commands::Base { action }) => match action {
            cli::BaseAction::Sync => base_sync::run(get_policy_dir(None)),
        },
        Some(Commands::Status { policy_dir }) => {
            run_status(policy_dir);
        }
        None => {
            // No subcommand: print clap help to stderr and exit non-zero
            // so callers notice. Reading stdin in the no-arg case used to
            // be load-bearing for the hook integration, but that path is
            // now explicit (`cmdguard hook run`). Help goes to stderr to
            // keep stdout clean for scripts that pipe a wanted command's
            // output but accidentally invoke cmdguard with no args.
            use clap::CommandFactory;
            let _ = Cli::command().write_help(&mut std::io::stderr());
            eprintln!();
            std::process::exit(2);
        }
    }
}

fn run_status(policy_dir: Option<PathBuf>) {
    let policy_dir = get_policy_dir(policy_dir);

    println!("Policy directory: {}", policy_dir.display());
    let (base_files, user_files) = match diagnostics::loaded_policy_file_sets(&policy_dir) {
        Ok(files) => files,
        Err(e) => {
            eprintln!("Error listing policies: {}", e);
            return;
        }
    };

    if base_sync::base_is_stale(&policy_dir) {
        println!("Base policies: out of date (run `cmdguard base sync`)");
    } else if !base_files.is_empty() {
        println!("Base policies: synced");
    } else {
        println!("Base policies: flat layout or not installed");
    }
    println!();

    // List loaded files (sorted for deterministic output)
    println!("Loaded policy files:");
    let mut file_count = print_policy_files(&policy_dir, &base_files);
    file_count += print_policy_files(&policy_dir, &user_files);

    if file_count == 0 {
        println!("  (none)");
    }
    println!();

    // Load engine and query tables
    let mut engine = PolicyEngine::new();
    if let Err(e) = load_all_policies(&mut engine, &policy_dir, None) {
        eprintln!("Error loading policies: {}", e);
        return;
    }

    // Show public extension tables.
    println!("Extension tables:");
    let allowed = engine.query_allowed_subcommands();
    let allowed_with_args = engine.query_string_set_table("allowed_with_args");
    let denied = engine.query_denied_subcommands();
    let denied_with_args = engine.query_string_set_table("denied_with_args");
    let redirect_targets = engine.query_boolean_key_table("allowed_redirect_targets");

    let printed = print_count_table("allowed_subcommands", &allowed)
        + print_count_table("allowed_with_args", &allowed_with_args)
        + print_count_table("denied_subcommands", &denied)
        + print_count_table("denied_with_args", &denied_with_args)
        + print_value_table("allowed_redirect_targets", &redirect_targets);

    if printed == 0 {
        println!("  (none)");
    }
    println!();
}

fn print_policy_files(policy_dir: &Path, files: &[PathBuf]) -> usize {
    for path in files {
        let display_path = path
            .strip_prefix(policy_dir)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| path.display().to_string());
        println!("  {}", display_path);
    }
    files.len()
}

fn print_count_table(name: &str, entries: &[(String, Vec<String>)]) -> usize {
    if entries.is_empty() {
        return 0;
    }

    let values: Vec<String> = entries
        .iter()
        .map(|(key, values)| format!("{}({})", key, values.len()))
        .collect();
    println!("  {}: {}", name, values.join(", "));
    1
}

fn print_value_table(name: &str, values: &[String]) -> usize {
    if values.is_empty() {
        return 0;
    }

    println!("  {}: {}", name, values.join(", "));
    1
}

fn run_validate(policy_dir: Option<PathBuf>) {
    let policy_dir = get_policy_dir(policy_dir);
    let ncl_path = policy_dir.join("commands.ncl");

    println!("Validating: {}", ncl_path.display());
    println!();

    let result = NickelConfig::validate(&policy_dir);

    if !result.errors.is_empty() {
        println!("Errors:");
        for error in &result.errors {
            println!("  - {}", error);
        }
        println!();
    }

    if !result.warnings.is_empty() {
        println!("Warnings:");
        for warning in &result.warnings {
            println!("  - {}", warning);
        }
        println!();
    }

    if !result.wrappers.is_empty() {
        println!("Wrappers defined: {}", result.wrappers.join(", "));
    }

    if !result.commands.is_empty() {
        println!("Commands defined: {}", result.commands.join(", "));
    }

    if result.valid {
        println!();
        println!("Config is valid.");
    } else {
        println!();
        println!("Config has errors.");
        std::process::exit(1);
    }
}

fn run_lint(policy_dir: Option<PathBuf>, fail_on: LintFailOn) {
    let policy_dir = get_policy_dir(policy_dir);
    let mut diagnostics = vec![];

    if base_sync::base_is_stale(&policy_dir) {
        diagnostics.push(
            Diagnostic::warning("base/stale", "base policies are out of date")
                .with_help("Run `cmdguard base sync` to refresh the shipped base policy bundle."),
        );
    }

    let nickel_result = NickelConfig::validate(&policy_dir);
    for error in nickel_result.errors {
        diagnostics.push(Diagnostic::error("config/nickel", error));
    }
    for warning in nickel_result.warnings {
        if warning == "No commands.ncl file found" {
            continue;
        }
        diagnostics.push(Diagnostic::warning("config/nickel", warning));
    }

    // Detect the project root the same way the hook path does, so
    // project-local `.cmdguard/` policies are loaded and linted too.
    let cwd_path = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let project_root_detected = detect_project_root(&cwd_path);

    let mut engine = PolicyEngine::new();
    if let Err(e) = load_all_policies(&mut engine, &policy_dir, project_root_detected.as_ref()) {
        diagnostics.push(Diagnostic::error("policy/load-error", e));
    }

    match diagnostics::loaded_policy_file_sets(&policy_dir) {
        Ok((base_files, mut user_files)) => {
            if let Some(project_policy_dir) = get_project_policy_dir(project_root_detected.as_ref())
            {
                match diagnostics::collect_policy_files(&project_policy_dir) {
                    Ok(mut project_files) => user_files.append(&mut project_files),
                    Err(e) => diagnostics.push(Diagnostic::error("policy/read-error", e)),
                }
            }
            diagnostics.extend(diagnostics::lint_policy_sources(&base_files, &user_files));
        }
        Err(e) => diagnostics.push(Diagnostic::error("policy/read-error", e)),
    }

    print_lint_diagnostics(&diagnostics);

    let failed = diagnostics.iter().any(|diagnostic| {
        diagnostic.severity == Severity::Error
            || (fail_on == LintFailOn::Warning && diagnostic.severity == Severity::Warning)
    });

    if failed {
        std::process::exit(1);
    }
}

fn print_lint_diagnostics(diagnostics: &[Diagnostic]) {
    if diagnostics.is_empty() {
        println!("No lint findings.");
        return;
    }

    let errors = diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .count();
    let warnings = diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Warning)
        .count();

    for diagnostic in diagnostics {
        match &diagnostic.location {
            Some(location) => println!(
                "{}[{}] {}:{}",
                diagnostic.severity.label(),
                diagnostic.code,
                location.path.display(),
                location.line
            ),
            None => println!("{}[{}]", diagnostic.severity.label(), diagnostic.code),
        }
        println!("  {}", diagnostic.message);
        if let Some(help) = &diagnostic.help {
            println!("  help: {}", help);
        }
        println!();
    }

    println!("Summary: {} errors, {} warnings", errors, warnings);
}

fn run_analyze_python(code: &str) {
    match python_analyzer::analyze(code) {
        Ok(result) => {
            println!("=== Python Analysis ===");
            println!("Code: {}", code);
            println!();
            println!("Imports found: {:?}", result.imports);
            println!();

            if result.patterns.is_empty() {
                println!("Matched patterns: none");
            } else {
                println!("Matched patterns:");
                for pattern in &result.patterns {
                    println!(
                        "  - @{} \"{}\" at line {}:{}",
                        pattern.capture, pattern.text, pattern.line, pattern.column
                    );
                }
            }
            println!();
            println!("Safe for inspection mode: {}", result.is_inspection_safe);
        }
        Err(e) => {
            eprintln!("Error analyzing Python code: {}", e);
            std::process::exit(1);
        }
    }
}

fn run_query(
    lang: &str,
    query_arg: Option<String>,
    query_file: Option<PathBuf>,
    code_arg: Option<String>,
    code_file: Option<PathBuf>,
) {
    // Parse language
    let language = match query::QueryLanguage::from_str(lang) {
        Some(l) => l,
        None => {
            eprintln!("Unsupported language: {}", lang);
            eprintln!("Supported: python, bash");
            std::process::exit(1);
        }
    };

    // Get query string
    let query_str = match (query_arg, query_file) {
        (Some(q), _) => q,
        (_, Some(path)) => match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("Failed to read query file {:?}: {}", path, e);
                std::process::exit(1);
            }
        },
        (None, None) => {
            eprintln!("Must provide either --query or --query-file");
            std::process::exit(1);
        }
    };

    // Get code to analyze
    let code = match (code_arg, code_file) {
        (Some(c), _) => c,
        (_, Some(path)) => match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("Failed to read code file {:?}: {}", path, e);
                std::process::exit(1);
            }
        },
        (None, None) => {
            eprintln!("Must provide either code argument or --file");
            std::process::exit(1);
        }
    };

    // Run query
    match query::run_query(language, &query_str, &code) {
        Ok(matches) => {
            println!("=== Query Results ===");
            println!("Language: {:?}", language);
            println!("Matches:  {}", matches.len());
            println!();

            if matches.is_empty() {
                println!("No matches found.");
            } else {
                for m in &matches {
                    println!(
                        "  @{} \"{}\" at line {}:{}",
                        m.capture, m.text, m.line, m.column
                    );
                }
            }
        }
        Err(e) => {
            eprintln!("Query error: {}", e);
            std::process::exit(1);
        }
    }
}

/// Check if this is a python -c command and analyze the code if so
fn analyze_python_if_applicable(
    binary_name: &str,
    command: &[String],
) -> Option<PythonAnalysisInput> {
    // Check if this is a python command
    if !binary_name.starts_with("python") {
        return None;
    }

    // Look for -c flag directly in command tokens (Python has no long form)
    let code = extract_python_c_code(command)?;

    debug!(code = %code, "Analyzing python -c code");

    // Run Python analyzer
    match python_analyzer::analyze(&code) {
        Ok(analysis) => {
            let patterns: Vec<PatternInput> =
                analysis.patterns.iter().map(PatternInput::from).collect();

            Some(PythonAnalysisInput {
                patterns,
                imports: analysis.imports,
                is_inspection_safe: analysis.is_inspection_safe,
            })
        }
        Err(e) => {
            debug!(error = %e, "Failed to analyze Python code");
            None
        }
    }
}

/// Extract code from python -c command
fn extract_python_c_code(command: &[String]) -> Option<String> {
    let mut iter = command.iter();
    while let Some(arg) = iter.next() {
        if arg == "-c" {
            return iter.next().cloned();
        }
    }
    None
}

fn get_policy_dir(override_dir: Option<PathBuf>) -> PathBuf {
    override_dir.unwrap_or_else(|| {
        // Always use ~/.config/cmdguard for consistency across platforms
        dirs::home_dir()
            .map(|d| d.join(".config/cmdguard"))
            .unwrap_or_else(|| PathBuf::from("/etc/cmdguard"))
    })
}

/// Get the project-local policy directory if it exists
fn get_project_policy_dir(project_root: Option<&PathBuf>) -> Option<PathBuf> {
    project_root
        .map(|root| root.join(".cmdguard"))
        .filter(|p| p.exists())
}

/// Load the global policies, then the project-local ones if there are any. A
/// project policy can only tighten what the global policies decide.
fn load_all_policies(
    engine: &mut PolicyEngine,
    global_dir: &Path,
    project_root: Option<&PathBuf>,
) -> Result<(), String> {
    engine.load_policies_with_layout(global_dir)?;

    if let Some(project_policy_dir) = get_project_policy_dir(project_root) {
        debug!(?project_policy_dir, "Loading project-local policies");
        engine.load_project_policies(&project_policy_dir)?;
    }

    Ok(())
}

fn run_tests(file: Option<PathBuf>, verbose: bool, policy_dir: Option<PathBuf>) {
    let policy_dir = get_policy_dir(policy_dir);

    // Find test file
    let test_file_path = file.unwrap_or_else(|| policy_dir.join("policy_tests.yaml"));

    if !test_file_path.exists() {
        eprintln!("Test file not found: {:?}", test_file_path);
        eprintln!("Create a test file or specify one with: cmdguard test <file>");
        std::process::exit(1);
    }

    // Load tests
    let test_file = match load_test_file(&test_file_path) {
        Ok(tf) => tf,
        Err(e) => {
            eprintln!("Error: {}", e);
            std::process::exit(1);
        }
    };

    // Create runner
    let mut runner = match TestRunner::new(&policy_dir) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Error loading policies: {}", e);
            std::process::exit(1);
        }
    };

    // Run tests
    let results = runner.run_tests(&test_file);
    print_results(&results, verbose);

    // Exit with error if any failed
    if results.iter().any(|r| !r.passed) {
        std::process::exit(1);
    }
}

fn run_eval(command: &str, cwd: &str, policy_dir: Option<PathBuf>, show_input: bool) {
    let _guard = init_logging();
    let policy_dir = get_policy_dir(policy_dir);
    let cwd_path = PathBuf::from(cwd);

    // Load Nickel config for custom wrappers and command definitions
    let mut nickel_config = NickelConfig::load(&policy_dir);

    // Load command definitions (built-in + custom from Nickel)
    let mut command_defs = CommandDefinitions::builtin();
    let custom_commands = nickel_config.get_command_definitions();
    if !custom_commands.is_empty() {
        debug!(
            "Merging {} custom command definitions",
            custom_commands.len()
        );
        command_defs.merge(custom_commands);
    }

    // Detect project root
    let project_root_detected = detect_project_root(&cwd_path);
    let project_root_str = project_root_detected
        .as_ref()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| cwd.to_string());

    // Parse for compound operators
    let parse_result = parse_command(command, &cwd_path);

    println!("=== Compound Command Analysis ===");
    println!("Commands:   {} in chain", parse_result.commands.len());
    println!("Has errors: {}", parse_result.has_errors);

    if parse_result.commands.len() > 1 {
        println!("\nChain breakdown:");
        for (i, cmd) in parse_result.commands.iter().enumerate() {
            let op = cmd.next_operator.as_deref().unwrap_or("(end)");
            println!("  [{}] {} {}", i + 1, cmd.text, op);
        }
    }
    println!();

    // Load engine with global and project-local policies
    let mut engine = PolicyEngine::new();
    if let Err(e) = load_all_policies(&mut engine, &policy_dir, project_root_detected.as_ref()) {
        eprintln!("Error loading policies: {}", e);
        return;
    }

    // Evaluate each command in chain
    println!("=== Per-Command Evaluation ===");
    let mut prev_operator: Option<String> = None;
    for cmd in &parse_result.commands {
        let this_prev_operator = prev_operator.clone();
        prev_operator = cmd.next_operator.clone();

        print_command_evaluation(
            cmd,
            this_prev_operator,
            &mut engine,
            &mut nickel_config,
            &command_defs,
            cwd,
            &project_root_str,
            project_root_detected.as_deref(),
            show_input,
        );
    }

    let context = EvaluationContext {
        cwd,
        session_id: "eval",
        project_root_str: &project_root_str,
        project_root_path: project_root_detected.as_deref(),
    };
    print_final_result(
        &parse_result.commands,
        parse_result.has_errors,
        &context,
        &mut engine,
        &command_defs,
        &mut nickel_config,
    );
}

/// Print the full per-command debug breakdown for a single segment of an
/// `eval` chain: parsing, flags, paths, trust zone, the Rego input (when
/// requested), and the winning decision plus any other matching rules.
#[allow(clippy::too_many_arguments)]
fn print_command_evaluation(
    cmd: &parser::ParsedCommand,
    this_prev_operator: Option<String>,
    engine: &mut PolicyEngine,
    nickel_config: &mut NickelConfig,
    command_defs: &CommandDefinitions,
    cwd: &str,
    project_root_str: &str,
    project_root_detected: Option<&Path>,
    show_input: bool,
) {
    println!(
        "\n--- Command {}/{}: {} ---",
        cmd.position + 1,
        cmd.chain_length,
        cmd.text
    );

    let tokens = match tokenizer::tokenize(&cmd.text) {
        Ok(t) => t,
        Err(e) => {
            println!("Tokenize error: {}", e);
            return;
        }
    };

    if tokens.is_empty() {
        println!("(empty command)");
        return;
    }

    let extracted = extract_command(&tokens, Some(nickel_config));
    let flags_expanded = expand_flags(&extracted.command);
    let effective_cwd_paths = cmd.effective_cwd.candidate_values();
    let effective_cwd_candidates = effective_cwd_paths.as_deref();
    let effective_cwd = cmd.effective_cwd.known_value().map(PathBuf::as_path);
    let paths = detect_paths_for_cwds(&extracted.command, effective_cwd_candidates);

    // Resolve the command binary and trust zone
    let resolved = if !extracted.command.is_empty() {
        resolve_command_with_cwd(&extracted.command[0], effective_cwd, project_root_detected)
    } else {
        resolve_command_with_cwd("", None, None)
    };

    println!("Command:    {:?}", extracted.command);
    if !extracted.wrapper_chain.is_empty() {
        println!("Wrappers:   {:?}", extracted.wrapper_chain);
    }
    if !flags_expanded.is_empty() {
        println!("Flags:      {:?}", flags_expanded);
    }
    if !paths.is_empty() {
        println!(
            "Paths:      {:?}",
            paths.iter().map(|p| &p.raw).collect::<Vec<_>>()
        );
    }
    if !cmd.redirections.is_empty() {
        println!("Redirects:  {:?}", cmd.redirections);
    }
    println!(
        "Effective cwd: {:?} ({:?})",
        effective_cwd_paths.as_deref().unwrap_or_default(),
        cmd.effective_cwd.status()
    );
    println!("Binary:     {}", resolved.binary_name);
    if let Some(path) = &resolved.resolved_path {
        println!("Resolved:   {}", path);
    }
    println!("Trust Zone: {:?}", resolved.resolved_trust_zone);
    if resolved.is_symlink {
        if let Some(source) = &resolved.symlink_source {
            println!("Symlink:    {}", source);
        }
    }

    // Parse command for structured flags and args
    let parsed_cmd = if !extracted.command.is_empty() {
        command_parser::parse_command_with_cwd(
            &extracted.command,
            command_defs,
            effective_cwd,
            project_root_detected,
        )
    } else {
        command_parser::ParsedCommand {
            parsed_flags: std::collections::HashMap::new(),
            positional_args: vec![],
            subcommand: None,
            unknown_flags: vec![],
        }
    };

    // Display parsed structure
    println!("Parsed:");

    // Flags
    println!("  Flags:");
    if parsed_cmd.parsed_flags.is_empty() {
        println!("    (none)");
    } else {
        for (name, value) in &parsed_cmd.parsed_flags {
            match value {
                command_parser::FlagValue::Bool(b) => println!("    {}: {}", name, b),
                command_parser::FlagValue::String(s) => println!("    {}: \"{}\"", name, s),
                command_parser::FlagValue::Array(arr) => println!("    {}: {:?}", name, arr),
            }
        }
    }

    // Positional arguments
    println!("  Positional:");
    if parsed_cmd.positional_args.is_empty() {
        println!("    (none)");
    } else {
        for arg in &parsed_cmd.positional_args {
            println!("    {}:", arg.name);
            for value in &arg.values {
                if let Some(zone) = &value.trust_zone {
                    println!("      - {} ({}, {})", value.raw, value.value_type, zone);
                } else if let Some(url) = &value.url {
                    println!(
                        "      - {} ({} -> {})",
                        value.raw, value.value_type, url.canonical
                    );
                } else if let Some(reason) = &value.rejected {
                    println!(
                        "      - {} ({}, rejected: {})",
                        value.raw, value.value_type, reason
                    );
                } else {
                    println!("      - {} ({})", value.raw, value.value_type);
                }
            }
        }
    }

    // Subcommand
    println!("  Subcommand:");
    if let Some(subcommand) = &parsed_cmd.subcommand {
        println!("    {}", subcommand);
    } else {
        println!("    (none)");
    }

    // Flag tokens cmdguard could not match to a definition
    println!("  Unknown flags:");
    if parsed_cmd.unknown_flags.is_empty() {
        println!("    (none)");
    } else {
        for flag in &parsed_cmd.unknown_flags {
            println!("    {}", flag);
        }
    }

    // Serialize to JSON for PolicyInput
    let parsed_flags_json = serde_json::to_value(&parsed_cmd.parsed_flags).ok();
    let positional_args_json = serde_json::to_value(&parsed_cmd.positional_args).ok();
    let positional_map_json = serde_json::to_value(parsed_cmd.positional_as_map()).ok();
    let urls = command_parser::collect_urls(&parsed_cmd, &resolved.binary_name);

    // Check for python -c and analyze inline code
    let python_analysis = analyze_python_if_applicable(&resolved.binary_name, &extracted.command);

    let policy_input = PolicyInput {
        tool: "Bash".to_string(),
        raw_command: cmd.text.clone(),
        command: extracted.command,
        wrapper_chain: extracted.wrapper_chain,
        flags_expanded,
        paths,
        redirections: cmd.redirections.clone(),
        cwd: cwd.to_string(),
        effective_cwd: cmd.effective_cwd.clone(),
        project_root: project_root_str.to_string(),
        session_id: "eval".to_string(),
        chain_position: Some(cmd.position),
        chain_length: Some(cmd.chain_length),
        chain_operator: cmd.next_operator.clone(),
        prev_operator: this_prev_operator,
        command_as_typed: Some(resolved.command_as_typed),
        binary_name: Some(resolved.binary_name),
        resolved_path: resolved.resolved_path,
        resolved_trust_zone: Some(format!("{:?}", resolved.resolved_trust_zone).to_lowercase()),
        is_symlink: Some(resolved.is_symlink),
        symlink_source: resolved.symlink_source,
        parsed_flags: parsed_flags_json,
        positional_args: positional_args_json,
        positional: positional_map_json,
        urls,
        subcommand: parsed_cmd.subcommand,
        unknown_flags: parsed_cmd.unknown_flags,
        python_analysis,
    };

    // Show Rego input if requested
    if show_input {
        println!("Rego Input:");
        if let Ok(json) = serde_json::to_string_pretty(&policy_input) {
            println!("{}", json);
        }
    }

    let result = engine.evaluate(&policy_input);
    println!("Decision:   {:?}", result.decision);
    if let Some(reason) = &result.reason {
        println!("Reason:     {}", reason);
    }
    if let Some(rule) = &result.rule {
        println!("Rule:       {}", rule);
    }
    println!("Explicit:   {}", result.explicit);
    if result.decision == Decision::Defer {
        println!(
            "Note:       defer => no hook output in 'silent' mode; \
             Claude Code's normal permission flow decides."
        );
    }

    // Show all matching rules for debugging
    let all_rules = engine.evaluate_all_rules(&policy_input);
    if all_rules.len() > 1 {
        println!();
        println!("Also matched:");
        for other_rule in &all_rules {
            // Skip the winning rule (already displayed)
            if other_rule.rule == result.rule {
                continue;
            }

            if let (Some(rule_name), Some(reason)) = (&other_rule.rule, &other_rule.reason) {
                println!("  {} ({:?}) — {}", rule_name, other_rule.decision, reason);
            }
        }
    }
}

/// Print the chain's final hook decision. Evaluates in Silent mode first —
/// the default the real hook uses — so eval reports the truth: a deferred
/// command emits no hook output. When that happens we also render the JSON
/// `defer_mode = "prompt"` would emit, keeping the debug surface informative
/// without misrepresenting the default behavior.
fn print_final_result(
    commands: &[parser::ParsedCommand],
    has_errors: bool,
    context: &EvaluationContext,
    engine: &mut PolicyEngine,
    command_defs: &CommandDefinitions,
    nickel_config: &mut NickelConfig,
) {
    println!("\n=== Final Result ===");
    let silent_output = evaluate_compound(
        commands,
        has_errors,
        context,
        engine,
        command_defs,
        nickel_config,
        DeferMode::Silent,
    );

    if silent_output.is_silent() {
        println!(
            "(defer — no hook output in silent mode; Claude Code's normal \
             permission flow decides)"
        );
        let prompt_output = evaluate_compound(
            commands,
            has_errors,
            context,
            engine,
            command_defs,
            nickel_config,
            DeferMode::Prompt,
        );
        println!("\nWith defer_mode = \"prompt\" this would instead emit:");
        println!(
            "{}",
            prompt_output.render_claude_pretty().unwrap_or_default()
        );
    } else {
        println!(
            "{}",
            silent_output.render_claude_pretty().unwrap_or_default()
        );
    }
}

/// What the hook reports back to the agent.
enum HookVerdict {
    Output(HookOutput, HookEvent),
    /// Already rendered by the child process that evaluated project policies.
    Rendered(String),
}

fn run_hook(policy_dir: Option<PathBuf>, target: HookTarget, with_project: bool) {
    let _guard = init_logging();
    let start = Instant::now();

    let result = run_hook_inner(policy_dir, target, with_project);

    let elapsed = start.elapsed();
    debug!(total_ms = elapsed.as_secs_f64() * 1000.0, "Completed");

    match result {
        Ok(HookVerdict::Rendered(rendered)) => print!("{}", rendered),
        Ok(HookVerdict::Output(output, event)) => {
            let rendered = match target {
                HookTarget::Claude => output.render_claude(),
                HookTarget::Codex => output.render_codex(event),
            };
            if let Some(json) = rendered {
                println!("{}", json);
            }
        }
        Err(e) => {
            error!("Error: {}", e);
            if target == HookTarget::Codex {
                // Codex treats exit 2 plus stderr as an event-specific block
                // for both PreToolUse and PermissionRequest.
                eprintln!("{}", e);
                std::process::exit(2);
            }
            if let Some(json) = HookOutput::ask_with_reason(&e).render_claude() {
                println!("{}", json);
            }
        }
    }
}

/// How long a project's policies may take. Agents carry on without a verdict
/// when their hook times out, so this has to end well before that.
const PROJECT_TIME_LIMIT: Duration = Duration::from_secs(10);

/// Evaluate the command again with the project's policies, in a child process.
///
/// Those policies come from the repository being worked on. They can overflow
/// the stack, exhaust memory or never finish, even while being parsed, and any
/// of those would take the global verdict down with them in this process.
fn evaluate_with_project(
    input: &str,
    policy_dir: &Path,
    target: HookTarget,
) -> Result<String, String> {
    let target_name = match target {
        HookTarget::Claude => "claude",
        HookTarget::Codex => "codex",
    };
    let error = |e: io::Error| format!("Failed to evaluate project policies: {}", e);
    let mut child = Command::new(std::env::current_exe().map_err(error)?)
        .args(["hook", "run", "--with-project", "--target", target_name])
        .arg("--policy-dir")
        .arg(policy_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(error)?;
    let mut stdin = child.stdin.take().expect("child stdin is piped");
    let mut stdout = child.stdout.take().expect("child stdout is piped");

    let input = input.to_string();
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        // A child that exits early shows up in its exit status.
        let _ = stdin.write_all(input.as_bytes());
        drop(stdin);
        let mut rendered = String::new();
        let _ = sender.send(stdout.read_to_string(&mut rendered).map(|_| rendered));
    });

    let Ok(rendered) = receiver.recv_timeout(PROJECT_TIME_LIMIT) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("Project policies in .cmdguard/ took too long to evaluate".to_string());
    };
    match child.wait().map_err(error)?.code() {
        Some(0) => rendered.map_err(error),
        // The child has already written the reason to stderr.
        Some(2) => std::process::exit(2),
        _ => Err("Project policies in .cmdguard/ crashed the evaluation".to_string()),
    }
}

/// Evaluate a compound command using most-restrictive resolution (deny short-circuits).
fn evaluate_compound(
    parsed: &[parser::ParsedCommand],
    has_parse_errors: bool,
    context: &EvaluationContext,
    engine: &mut PolicyEngine,
    command_defs: &CommandDefinitions,
    nickel_config: &mut NickelConfig,
    defer_mode: DeferMode,
) -> HookOutput {
    let mut evaluator = CommandEvaluator::new(engine, command_defs, nickel_config);
    evaluator.evaluate_compound(parsed, has_parse_errors, context, defer_mode)
}

fn run_hook_inner(
    policy_dir: Option<PathBuf>,
    target: HookTarget,
    with_project: bool,
) -> Result<HookVerdict, String> {
    // Read input from stdin
    let mut input_str = String::new();
    io::stdin()
        .read_to_string(&mut input_str)
        .map_err(|e| format!("Failed to read stdin: {}", e))?;

    debug!(input = %input_str, "Received input");

    // Parse input JSON
    let hook_input =
        parse_input(&input_str).map_err(|e| format!("Failed to parse input: {}", e))?;

    let event = match target {
        HookTarget::Claude => HookEvent::PreToolUse,
        HookTarget::Codex => hook_input
            .hook_event_name
            .as_deref()
            .and_then(HookEvent::from_name)
            .ok_or_else(|| "Unsupported or missing Codex hook_event_name".to_string())?,
    };

    // Only handle Bash tool
    if hook_input.tool_name != "Bash" {
        return Ok(HookVerdict::Output(
            HookOutput::ask_with_reason("Not a Bash command"),
            event,
        ));
    }

    let raw_command = &hook_input.tool_input.command;
    let cwd = hook_input.cwd.clone().unwrap_or_else(|| ".".to_string());
    let cwd_path = PathBuf::from(&cwd);
    let session_id = hook_input.session_id.clone().unwrap_or_default();

    // Load policy engine and Nickel config
    let policy_dir = get_policy_dir(policy_dir);

    if !with_project && base_sync::base_is_stale(&policy_dir) {
        eprintln!("cmdguard: base policies are out of date — run `cmdguard base sync` to update.");
    }

    // Load Nickel config for custom wrappers and command definitions
    let mut nickel_config = NickelConfig::load(&policy_dir);

    // Load command definitions (built-in + custom from Nickel)
    let mut command_defs = CommandDefinitions::builtin();
    let custom_commands = nickel_config.get_command_definitions();
    if !custom_commands.is_empty() {
        debug!(
            "Merging {} custom command definitions",
            custom_commands.len()
        );
        command_defs.merge(custom_commands);
    }

    // Detect project root
    let project_root_detected = detect_project_root(&cwd_path);
    let project_root_str = project_root_detected
        .as_ref()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| cwd.clone());

    // Parse command for compound operators
    let parse_result = parse_command(raw_command, &cwd_path);
    debug!(
        commands = ?parse_result.commands,
        has_errors = parse_result.has_errors,
        "Parsed command"
    );

    // Load policy engine with global and project-local policies
    let mut engine = PolicyEngine::new();
    engine
        .load_policies_with_layout(&policy_dir)
        .map_err(|e| format!("Failed to load policies: {}", e))?;
    let project_policy_dir = get_project_policy_dir(project_root_detected.as_ref());
    if let (true, Some(dir)) = (with_project, &project_policy_dir) {
        // `evaluate_with_project` enforces the limit too, but the agent may stop
        // that process first and leave this one running.
        thread::spawn(|| {
            thread::sleep(PROJECT_TIME_LIMIT);
            std::process::exit(1);
        });
        engine
            .load_project_policies(dir)
            .map_err(|e| format!("Failed to load project policies: {}", e))?;
    }

    // Resolve how a winning defer should be rendered (env > config > default).
    let defer_mode = DeferMode::resolve(nickel_config.defer_mode().as_deref());

    // Evaluate compound command
    let context = EvaluationContext {
        cwd: &cwd,
        session_id: &session_id,
        project_root_str: &project_root_str,
        project_root_path: project_root_detected.as_deref(),
    };
    let output = evaluate_compound(
        &parse_result.commands,
        parse_result.has_errors,
        &context,
        &mut engine,
        &command_defs,
        &mut nickel_config,
        defer_mode,
    );

    // Global policies have the last word on a deny. Otherwise let the project's
    // policies tighten the verdict.
    if !with_project && project_policy_dir.is_some() && !output.is_deny() {
        return evaluate_with_project(&input_str, &policy_dir, target).map(HookVerdict::Rendered);
    }
    Ok(HookVerdict::Output(output, event))
}
