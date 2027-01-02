//! Top-level CLI argument types: the `Cli` parser and the `Commands` enum.
//!
//! Split out of `cli/mod.rs`; the command routing that consumes these lives in
//! `cli::run`. Re-exported from `cli` (`pub use args::*;`).

use clap::{Parser, Subcommand, ValueEnum};
use clap_complete::Shell;

use super::subcommands::{
    DebugCommands, ProfileCommands, SnapshotCommands, TestSnapshotCommands, XlfCommands,
};

/// `al-explorer authenticate <cmd>`.
///
/// A free-form `String` here meant `al authenticate clera` fell through the
/// daemon's dispatch to the login branch and started a real browser or
/// device-code flow, then failed the response contract after the login had
/// already happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AuthenticateCommand {
    Login,
    Status,
    Clear,
}

impl AuthenticateCommand {
    /// The wire value the daemon dispatches on.
    pub fn as_str(self) -> &'static str {
        match self {
            AuthenticateCommand::Login => "login",
            AuthenticateCommand::Status => "status",
            AuthenticateCommand::Clear => "clear",
        }
    }
}

/// The options of a command that can run tests on Business Central.
#[derive(clap::Args)]
pub struct LiveArgs {
    /// Run the tests that need Business Central on the server of the launch
    /// configuration. Without it they are skipped. This executes code there.
    #[arg(long)]
    pub live: bool,
    /// Allow a Production environment
    #[arg(long = "allow-production", requires = "live")]
    pub allow_production: bool,
    /// Company the live tests run in (default: startupCompany of the launch
    /// configuration, else the server's default company)
    #[arg(long, requires = "live")]
    pub company: Option<String>,
    /// Limit for all live tests together in milliseconds
    #[arg(
        long = "live-timeout-ms",
        value_name = "MS",
        requires = "live",
        default_value_t = 1_800_000
    )]
    pub live_timeout_ms: u64,
}

/// Standalone Field Journey formats.
#[derive(clap::Args)]
#[group(skip)]
pub struct JourneyExport {
    /// Search one named dependency with complete embedded AL source from the
    /// selected file's project. Text and JSON only. Ambiguous versions fail.
    #[arg(long, value_name = "NAME", conflicts_with = "journey_format")]
    pub include_package: Option<String>,
    /// Include one hop of resolved calls to procedures that write the field
    #[arg(long)]
    pub callers: bool,
    /// Markdown with source links
    #[arg(long, group = "journey_format")]
    pub markdown: bool,
    /// Linked SVG diagram
    #[arg(long, group = "journey_format")]
    pub svg: bool,
    /// Offline HTML with a diagram and expandable evidence
    #[arg(long, group = "journey_format")]
    pub html: bool,
    /// Save a new report in an existing directory in the declaration project.
    /// Requires --markdown, --html or --svg. Never overwrites a file.
    #[arg(long, value_name = "PATH", requires = "journey_format")]
    pub output: Option<std::path::PathBuf>,
}

#[derive(Parser)]
#[command(
    name = "al-explorer",
    version,
    about = "AL development toolkit for Business Central"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,

    /// Output as JSON
    #[arg(long, global = true)]
    pub json: bool,

    /// Per-request deadline in milliseconds. Overrides AL_REQUEST_TIMEOUT_MS.
    /// For test-run-all and test-mutate use --request-timeout-ms instead.
    /// A request blocked on the dependency source index keeps waiting while
    /// that index makes progress, whatever this is set to.
    #[arg(long, global = true, value_name = "MS")]
    pub timeout_ms: Option<u64>,

    /// Print JSON on one line instead of indented. Implies --json.
    #[arg(long, global = true)]
    pub compact: bool,

    /// Return at most N rows from a list-returning command. The response
    /// reports `total` and `truncated`.
    #[arg(long, global = true, value_name = "N")]
    pub limit: Option<usize>,

    /// Skip the first N rows, for paging with --limit.
    #[arg(long, global = true, value_name = "N")]
    pub offset: Option<usize>,

    /// Keep only these fields on each row, comma separated
    /// (for example --fields kind,id,name). Implies --json.
    #[arg(long, global = true, value_name = "NAMES", value_delimiter = ',')]
    pub fields: Vec<String>,

    /// Which part of the loaded symbol space to report on: workspace,
    /// packages or all. Applies to impact (and impact --table), entrypoints,
    /// intercept and graph.
    #[arg(long, global = true, value_name = "SCOPE")]
    pub scope: Option<String>,

    /// Tenant GUID, typed in full. Every command that connects to a Business
    /// Central cloud tenant (download-symbols --source server, publish, debug,
    /// snapshot, test-run, authenticate) refuses without it, or when it differs
    /// from the `tenant` in launch.json. The tenant must be listed in
    /// ~/.config/bc-tenants.json (path from BC_TENANTS_FILE).
    #[arg(long, global = true, value_name = "GUID")]
    pub tenant: Option<String>,

    /// The customer issue this work is for. A tenant of kind customer in the
    /// registry is refused without it. A demo tenant needs none.
    #[arg(long, global = true, value_name = "TEXT")]
    pub purpose: Option<String>,

    /// Ask on the terminal for the tenant GUID, and for a customer tenant the
    /// purpose, when they are not on the command line. The editor tasks use it.
    /// Without a terminal the command refuses as it does without this flag.
    #[arg(long, global = true)]
    pub ask_tenant: bool,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Check ALTool and the .NET SDK and show installation guidance
    Setup,
    /// Diagnose issues (green/red checklist)
    Doctor,
    /// Download symbols for current project
    DownloadSymbols {
        /// Project directory (default: current dir)
        #[arg(short, long)]
        project: Option<String>,
        /// Download source: "server" (from BC instance) or "nuget" (from NuGet feeds)
        #[arg(short, long)]
        source: Option<String>,
    },
    /// Fuzzy symbol search across packages
    #[command(after_help = "\
Examples:
  al-explorer search Customer
  al-explorer search \"Sales Post\" --limit 5
  al-explorer search Customer --json")]
    Search { query: String },
    /// Look up object by type and name
    #[command(after_help = "\
Examples:
  al-explorer object table Customer
  al-explorer object codeunit \"Sales-Post\"
  al-explorer object page \"Customer Card\" --json")]
    Object {
        #[arg(value_name = "TYPE")]
        kind: String,
        name: String,
        /// Wait for the call graph when a workspace object's fields and
        /// methods are not loaded yet, instead of answering without them
        #[arg(long)]
        wait_for_members: bool,
    },
    /// Look up object by type and numeric ID
    ById {
        #[arg(value_name = "TYPE")]
        kind: String,
        id: i32,
        /// Wait for the call graph when a workspace object's fields and
        /// methods are not loaded yet, instead of answering without them
        #[arg(long)]
        wait_for_members: bool,
    },
    /// Show the strongest available source representation for an object
    Source {
        name: String,
        /// Narrow the lookup to one AL object kind
        #[arg(long)]
        kind: Option<String>,
        /// Narrow the lookup to one symbol package (or "workspace")
        #[arg(long)]
        package: Option<String>,
        /// Return one procedure declaration/body
        #[arg(long, conflicts_with = "trigger")]
        procedure: Option<String>,
        /// Return one trigger declaration/body
        #[arg(long, conflicts_with = "procedure")]
        trigger: Option<String>,
        /// List the object's procedures and triggers with signatures and line
        /// ranges, without their bodies
        #[arg(long, conflicts_with_all = ["procedure", "trigger"])]
        list_procedures: bool,
    },
    /// Show the file and line where an object is declared
    #[command(after_help = "\
Examples:
  al-explorer location \"Sales-Post\"
  al-explorer location \"Customer Card\" --kind page --json")]
    Location {
        name: String,
        /// Narrow the lookup to one AL object kind
        #[arg(long)]
        kind: Option<String>,
        /// Narrow the lookup to one symbol package (or "workspace")
        #[arg(long)]
        package: Option<String>,
    },
    /// Find event publishers matching a name
    Events { name: String },
    /// Find event subscribers matching a name
    Subscribers { event: String },
    /// Resolve the publisher behind the EventSubscriber attribute at FILE:LINE
    EventSource {
        /// File containing the subscriber
        #[arg(long)]
        file: String,
        /// 1-based line of the subscriber attribute or its procedure
        #[arg(long)]
        line: u32,
    },
    /// Show base + all extensions merged
    Composed {
        /// Object kind (table, page, …) or — with one argument — the name
        #[arg(value_name = "TYPE_OR_NAME", required_unless_present = "name")]
        kind: Option<String>,
        /// Object name (omit to resolve the kind by name automatically)
        #[arg(value_name = "NAME", conflicts_with = "name")]
        name_positional: Option<String>,
        /// Object name, spelled out. One positional means the name and two mean
        /// kind then name, so a name that could pass for a kind is ambiguous.
        /// This flag settles it: `composed --name 'Item'`, or with a kind,
        /// `composed table --name 'Item'`
        #[arg(long = "name", value_name = "VALUE")]
        name: Option<String>,
    },
    /// List loaded packages with stats
    Packages,
    /// Show dependency graph
    Deps,
    /// Compile the AL project (alc when the toolchain is found, else native; see al.useOfficialCompiler)
    #[command(
        alias = "build",
        after_help = "\
Examples:
  al-explorer compile
  al-explorer compile --project /path/to/project
  al-explorer compile --json"
    )]
    Compile {
        /// Project directory (default: current dir)
        #[arg(short, long)]
        project: Option<String>,
    },
    /// Build a deployable .app natively (pure Rust, no Microsoft alc)
    PackNative {
        /// Project directory (default: current dir)
        #[arg(short, long)]
        project: Option<String>,
        /// Output .app path (default: output/PUBLISHER_NAME_VERSION.app in the project)
        #[arg(short, long)]
        out: Option<String>,
        /// After the native checks pass, compile the source with the Microsoft
        /// AL compiler (alc) and name the differences between its package and
        /// the native one. An alc error stops the build, a difference does not.
        /// Requires a discovered toolchain (AL_TOOL_PATH or an installed ALTool).
        #[arg(long)]
        validate: bool,
        /// Code analyzers alc runs during --validate (comma-separated, e.g.
        /// CodeCop,UICop). Default: the project's `al.codeAnalyzers`, with any
        /// custom analyzer an untrusted project names left out. An empty value
        /// runs none.
        #[arg(long, requires = "validate")]
        analyzers: Option<String>,
    },
    /// Run native lint rules on AL file(s)
    #[command(after_help = "\
Examples:
  al-explorer lint src/Customer.al
  al-explorer lint src
  al-explorer lint --all
  al-explorer lint src/Sales.al --json")]
    Lint {
        /// Files or directories to lint. Directories include the .al files below them.
        /// With several inputs, --json returns one array of per-file diagnostics or errors.
        #[arg(
            num_args = 0..,
            conflicts_with = "all",
            required_unless_present_any = ["all", "analyzers"],
        )]
        file: Vec<String>,
        /// Lint all .al files in the project
        #[arg(long)]
        all: bool,
        /// Refused: lint never ran Microsoft's analyzers. Kept so old scripts
        /// get an explanation instead of a parse error.
        #[arg(long, hide = true)]
        analyzers: Option<String>,
    },
    /// Format one AL file, stdin or the whole project
    #[command(after_help = "\
Examples:
  al-explorer format src/Customer.al
  al-explorer format src/Customer.al --check
  al-explorer format --all --check")]
    Format {
        /// File to format. Use --all for the project or --stdin for piped text
        #[arg(
            conflicts_with_all = ["stdin", "all"],
            required_unless_present_any = ["stdin", "all"],
        )]
        file: Option<String>,
        /// Check formatting without modifying (exit 1 if different)
        #[arg(long)]
        check: bool,
        /// Read from stdin instead of a file
        #[arg(long, conflicts_with = "all")]
        stdin: bool,
        /// Format all .al files in the project directory
        #[arg(long)]
        all: bool,
    },
    /// Extract document symbols (file outline) from an AL file
    Symbols { file: String },
    /// Show type info at a position (hover equivalent)
    #[command(after_help = "\
Examples:
  al-explorer hover src/Customer.al 42 15
  al-explorer hover src/Customer.al 42 15 --json")]
    Hover {
        file: String,
        /// Line number (1-based)
        line: u32,
        /// Column number (1-based)
        col: u32,
    },
    /// Find definition of symbol at a position
    #[command(after_help = "\
Examples:
  al-explorer definition src/Customer.al 42 15
  al-explorer definition src/Customer.al 42 15 --json")]
    Definition {
        file: String,
        /// Line number (1-based)
        line: u32,
        /// Column number (1-based)
        col: u32,
    },
    /// Find all references to symbol at a position
    References {
        /// Also search original AL source in this loaded dependency (package name).
        #[arg(long)]
        include_package: Option<String>,
        file: String,
        /// Line number (1-based)
        line: u32,
        /// Column number (1-based)
        col: u32,
    },
    /// Map a Business Central AL call stack to local declarations offline.
    Stack {
        /// Copy details text file (default: standard input)
        file: Option<std::path::PathBuf>,
        /// Local AL app directory (default: discover from current directory)
        #[arg(long, value_name = "DIR")]
        project: Option<std::path::PathBuf>,
    },
    /// Trace a table field offline in the supplied files and directories.
    ///
    /// Select the field name at its declaration or an unambiguous use, using
    /// a 1-based line and UTF-16 column. Include the declaration as a file
    /// or via --source-dir when selecting a use in another file.
    /// Reports static assignment, two-argument Record.Validate, read and
    /// unknown sites. Dynamic targets and runtime flow are outside the scan.
    #[command(
        after_help = "Example: al-explorer field-journey Dispatch.al 8 18 Card.al --source-dir src --json\n  al-explorer field-journey Client.al 4 13 --include-package \"Journey Tools\" --callers --json"
    )]
    FieldJourney {
        #[command(flatten)]
        export: JourneyExport,
        file: std::path::PathBuf,
        line: u32,
        col: u32,
        /// Additional AL source files to include in this search
        sources: Vec<std::path::PathBuf>,
        /// Recursively include AL files from this directory (repeatable).
        /// No directories are scanned by default.
        #[arg(long = "source-dir", value_name = "DIR")]
        source_dirs: Vec<std::path::PathBuf>,
    },
    /// Show signature help for function call at a position
    Signature {
        file: String,
        /// Line number (1-based)
        line: u32,
        /// Column number (1-based)
        col: u32,
    },
    /// Clear the local symbol cache
    ClearCache,
    /// Stop the existing daemon for the current project without starting one
    #[command(name = "daemon-shutdown")]
    DaemonShutdown,
    /// Get completions at a position
    Completions {
        file: String,
        /// Line number (1-based)
        line: u32,
        /// Column number (1-based)
        col: u32,
    },
    /// Rename a symbol across file(s)
    #[command(after_help = "\
Examples:
  al-explorer rename src/Customer.al 42 15 NewName
  al-explorer rename src/Customer.al 42 15 NewName --dry-run
  al-explorer rename src/Customer.al 42 15 NewName --json")]
    Rename {
        file: String,
        /// Line number (1-based)
        line: u32,
        /// Column number (1-based)
        col: u32,
        /// New name for the symbol
        new_name: String,
        /// Preview changes without applying
        #[arg(long)]
        dry_run: bool,
    },
    /// List native lint and workspace-check rules.
    Rules,
    /// List all compiler error codes from CodeAnalysis
    #[command(name = "error-codes")]
    ErrorCodes,
    /// List all built-in types and methods from CodeAnalysis
    Builtins,
    /// Generate shell completion scripts (bash, zsh, fish, elvish, powershell)
    #[command(
        name = "generate-completions",
        after_help = "\
Examples:
  al-explorer generate-completions bash
  al-explorer generate-completions zsh
  al-explorer generate-completions fish
  al-explorer generate-completions bash >> ~/.bash_completion
  al-explorer generate-completions fish > ~/.config/fish/completions/al-explorer.fish"
    )]
    GenerateCompletions {
        /// Shell to generate completions for (bash, zsh, fish, elvish, powershell)
        shell: Shell,
    },
    /// Show version info
    Version,
    /// Show folding ranges for an AL file
    Folding { file: String },
    /// Show semantic tokens for an AL file
    Tokens { file: String },
    /// Parse an AL file and show parse info
    Parse { file: String },
    /// Compute cyclomatic/cognitive complexity metrics for AL file(s)
    #[command(after_help = "\
Examples:
  al-explorer metrics src/Customer.al
  al-explorer metrics --all")]
    Metrics {
        /// File to analyse. Use --all for the project
        #[arg(conflicts_with = "all", required_unless_present = "all")]
        file: Option<String>,
        /// Analyse all .al files in the project directory
        #[arg(long)]
        all: bool,
        /// Cyclomatic complexity threshold for hotspot warnings (default: 10)
        #[arg(long, default_value = "10")]
        threshold_cyclomatic: u32,
        /// Cognitive complexity threshold for hotspot warnings (default: 15)
        #[arg(long, default_value = "15")]
        threshold_cognitive: u32,
    },
    /// Detect SQL anti-patterns across the workspace (FindFirst in loops, unfiltered FindSet, etc.)
    #[command(name = "sql-scan")]
    SqlScan,
    /// Show inlay hints for an AL file
    Hints {
        file: String,
        /// Start line of range (1-based, optional)
        #[arg(long)]
        start_line: Option<u32>,
        /// End line of range (1-based, optional)
        #[arg(long)]
        end_line: Option<u32>,
    },
    /// Report fixable diagnostics for an AL file. Automatic source edits for the
    /// common annotations are applied by the dedicated `add-application-area`,
    /// `add-tooltips` and `add-data-classification` commands; this command lists
    /// diagnostics and applies any fixes the native analyzers register.
    #[command(after_help = "\
Examples:
  al-explorer fix src/Customer.al
  al-explorer fix --dry-run
  al-explorer fix --all")]
    Fix {
        /// File to fix. With --dry-run and no file, the whole project is previewed
        #[arg(
            conflicts_with = "all",
            required_unless_present_any = ["all", "dry_run"],
        )]
        file: Option<String>,
        /// Fix every .al file in the project
        #[arg(long)]
        all: bool,
        /// Preview changes without applying
        #[arg(long)]
        dry_run: bool,
        /// Only apply fixes for specific rule code
        #[arg(long)]
        rule: Option<String>,
    },
    /// Generate permission set from workspace objects
    Permissions {
        /// Output format: "al" (default) or "xml"
        #[arg(long, default_value = "al")]
        format: String,
        /// Permission set name
        #[arg(long, default_value = "Generated Permissions")]
        name: String,
        /// Permission set ID (for AL format)
        #[arg(long, default_value = "50100")]
        id: i64,
        /// Role ID (for XML format)
        #[arg(long, default_value = "GENERATED")]
        role_id: String,
    },
    /// Compile AL project into .app file
    Package,
    /// Build a standard .app with inspectable generated AL, excluding original AL files
    ///
    /// Runs locally in Rust. Unsupported inputs fail without a source fallback.
    /// This is not an encrypted file or a Business Central on-premises runtime package.
    PackCompiled {
        /// Directory containing app.json (default: discover from the working directory)
        #[arg(short, long)]
        project: Option<std::path::PathBuf>,
        /// New .app file (default: output/ID_VERSION.compiled.app, or .bytecode.app with --require-bytecode)
        #[arg(short, long, visible_alias = "output")]
        out: Option<std::path::PathBuf>,
        /// Require at least one procedure and bytecode for every procedure and trigger.
        /// Enables bounded calls to same-codeunit local numeric helpers with exact argument types.
        /// Boolean procedures can compare same-type numeric parameters with each other or with signed numeric literals.
        /// Generated AL, metadata and instructions remain inspectable.
        #[arg(long)]
        require_bytecode: bool,
    },
    /// Compile the project and publish the .app to the Business Central dev API
    ///
    /// Reads the server from `.vscode/launch.json` or `.zed/debug.json`.
    /// Credentials come from `BC_ACCESS_TOKEN` (AAD) or
    /// `BC_USERNAME`/`BC_PASSWORD` (UserPassword, Windows).
    Publish {
        /// Launch configuration name (the first AL configuration if omitted)
        #[arg(long)]
        config: Option<String>,
        /// Deploy incrementally through the RAD API instead of a full upload
        #[arg(long)]
        incremental: bool,
        /// Publish a package built by the native emitter, which Microsoft's
        /// compiler has not checked
        #[arg(long)]
        allow_unverified_native: bool,
    },
    /// Create a new AL project
    New {
        /// Directory for the new project
        dir: String,
        /// Project name
        #[arg(short, long, default_value = "MyApp")]
        name: String,
        /// Publisher name
        #[arg(short, long, default_value = "Default Publisher")]
        publisher: String,
        /// Built-in template name or a user template from the configured template directory
        #[arg(short, long, default_value = "default")]
        template: String,
        /// AL runtime version; the matching minimum application version is derived automatically
        #[arg(long, default_value = "17.0")]
        runtime: String,
        /// App id for app.json (a GUID, default: a fresh one)
        #[arg(long, value_name = "GUID")]
        app_id: Option<String>,
        /// Cloud environment name for the cloud launch entries (default: sandbox)
        #[arg(long, value_name = "NAME")]
        environment: Option<String>,
    },
    /// Generate .zed/debug.json with AL debug configurations
    InitDebug,
    /// Show workspace diagnostics (memory stats, object counts)
    Diag,
    /// Authenticate to Business Central (browser-based OAuth).
    ///
    /// For non-interactive environments (CI, scripting), `BC_USERNAME` and
    /// `BC_PASSWORD` are read as a fallback, so the credential stays off the
    /// command line.
    Authenticate {
        /// Subcommand: login (default), status, clear
        #[arg(value_enum, default_value_t = AuthenticateCommand::Login)]
        cmd: AuthenticateCommand,
        /// Sign in with a device code only. The code and URL are printed to
        /// stderr and no browser is opened, which suits SSH, CI and remote
        /// hosts. Applies to `login`.
        #[arg(long)]
        device_code: bool,
    },
    /// Trace event propagation chain
    Trace {
        /// Event name to trace
        event: String,
        /// Maximum trace depth
        #[arg(short, long, default_value = "10")]
        depth: usize,
        /// Show the full multi-hop propagation TREE (follows procedure calls
        /// between events and marks cycles) instead of the flat subscriber list.
        #[arg(long)]
        tree: bool,
    },
    /// Event interception map: every publisher with its subscribers + counts,
    /// plus orphan subscribers (targeting a missing event), for the whole workspace.
    Intercept,
    /// Find entry point procedures (no incoming calls)
    Entrypoints,
    /// Export insight graph
    Graph {
        /// Export format: "json" (the full graph), "dot", or "summary" (default: node and edge counts)
        #[arg(short, long, default_value = "summary", value_parser = ["summary", "json", "dot"])]
        format: String,
    },
    /// Show insight graph statistics
    #[command(name = "insight-stats")]
    InsightStats,
    /// Find unused code (procedures, fields, orphaned subscribers)
    #[command(name = "dead-code")]
    DeadCode {
        /// Count callers in one loaded dependency by name. Requires embedded AL source.
        #[arg(long)]
        include_package: Option<String>,
    },
    /// Dependency impact analysis — who consumes this symbol?
    Impact {
        /// Symbol to analyze (e.g., "Customer", "Customer.\"Credit Limit\"", "Sales-Post.PostDocument")
        symbol: String,
        /// Table-centric view: group consumers of this TABLE by object with
        /// operation kinds (variable / parameter / relation / extends).
        #[arg(long)]
        table: bool,
    },
    /// Find integration points (events) for an object, table, or event
    #[command(name = "suggest-event")]
    SuggestEvent {
        /// Object name to trace (e.g. "Sales-Post")
        #[arg(long)]
        object: Option<String>,
        /// AL object kind used when the name exists in more than one kind
        #[arg(long)]
        kind: Option<String>,
        /// Procedure name within the object
        #[arg(long)]
        procedure: Option<String>,
        /// Table name: the events it publishes and the events with a var record
        /// of it. With --object, keep only events with a var record of it
        #[arg(long)]
        table: Option<String>,
        /// Keep events with a var record whose table has this field. With
        /// --table, that table must have it
        #[arg(long)]
        field: Option<String>,
        /// Event name to trace downstream (requires --object)
        #[arg(long, requires = "object")]
        event: Option<String>,
    },
    /// AL debug session commands
    Debug {
        #[command(subcommand)]
        subcmd: DebugCommands,
    },
    /// BC snapshot debugging commands
    Snapshot {
        #[command(subcommand)]
        subcmd: SnapshotCommands,
    },
    /// BC CPU profiling commands
    Profile {
        #[command(subcommand)]
        subcmd: ProfileCommands,
    },
    /// XLIFF translation commands (generate, refresh, find untranslated, suggest)
    Xlf {
        #[command(subcommand)]
        subcmd: XlfCommands,
    },
    /// Add ApplicationArea to all page/report controls missing it
    #[command(name = "add-application-area")]
    AddApplicationArea {
        /// ApplicationArea value (default: All)
        #[arg(long, default_value = "All")]
        value: String,
        /// Preview changes without applying
        #[arg(long)]
        dry_run: bool,
    },
    /// Add Tooltips to page controls from base app symbol data
    #[command(name = "add-tooltips")]
    AddTooltips {
        /// Source table name to copy tooltips from
        #[arg(long)]
        from_table: String,
        /// Preview changes without applying
        #[arg(long)]
        dry_run: bool,
    },
    /// Add DataClassification to all table fields missing it
    #[command(name = "add-data-classification")]
    AddDataClassification {
        /// DataClassification value (default: CustomerContent)
        #[arg(long, default_value = "CustomerContent")]
        value: String,
        /// Preview changes without applying
        #[arg(long)]
        dry_run: bool,
    },
    /// Discover test codeunits in the workspace
    Tests,
    /// Run the tests of a codeunit. Tests that need Business Central are skipped without --live
    #[command(name = "test-run")]
    TestRun {
        /// Codeunit object ID to run
        codeunit: i64,
        /// Optional codeunit name (used in output)
        #[arg(long)]
        name: Option<String>,
        /// Run only this specific test method
        #[arg(long)]
        method: Option<String>,
        /// Read the source-spelled method from the inline Zed task environment
        #[arg(long, hide = true, conflicts_with = "method")]
        zed_method: bool,
        /// Named launch config of a live run (defaults to first)
        #[arg(long, requires = "live")]
        config: Option<String>,
        #[command(flatten)]
        live: LiveArgs,
        /// Stop in the breakpoints of this debugger: the debug context
        /// that `debug start` and the launch of the debug adapter print
        #[arg(
            long = "debug-context",
            value_name = "CONTEXT",
            requires = "live",
            allow_hyphen_values = true
        )]
        debug_context: Option<String>,
    },
    /// Show test coverage summary
    TestCoverage,
    /// Run mutation testing on workspace AL files
    #[command(name = "test-mutate")]
    TestMutate {
        /// Restrict to these files (optional; default: files reachable from tests)
        #[arg(long, num_args = 1..)]
        files: Vec<String>,
        /// Enable parallel variant execution (advisory)
        #[arg(long)]
        parallel: bool,
        /// Per-variant timeout in milliseconds
        #[arg(long)]
        timeout_ms: Option<u64>,
        /// Deadline for the entire request, including project loading
        #[arg(long, value_name = "MS")]
        request_timeout_ms: Option<u64>,
    },
    /// Show which tests are affected by a set of changed files
    #[command(name = "test-affected")]
    TestAffected {
        /// File paths considered changed (space-separated)
        #[arg(num_args = 1..)]
        files: Vec<String>,
    },
    /// Show the routing decision for every discovered test. `interp` and
    /// supported `interpRecord` tests run locally; platform-dependent tests
    /// route to live BC.
    #[command(name = "test-classify")]
    TestClassify,
    /// Validate or compare test execution snapshot files.
    #[command(name = "test-snapshot")]
    TestSnapshot {
        #[command(subcommand)]
        subcmd: TestSnapshotCommands,
    },
    /// Show persisted test result history
    #[command(name = "test-results")]
    TestResults {
        /// Filter to a specific codeunit ID
        #[arg(long)]
        codeunit: Option<i64>,
        /// Filter to a specific method name (requires --codeunit)
        #[arg(long, requires = "codeunit")]
        method: Option<String>,
    },
    /// Run all discovered tests, optionally writing JUnit/Cobertura output.
    /// Tests that need Business Central are skipped without --live.
    /// Exits 4 if every selected test was skipped. An unmatched filter is an error.
    #[command(name = "test-run-all")]
    TestRunAll {
        /// Run codeunits in parallel
        #[arg(long)]
        parallel: bool,
        /// Per-test timeout in milliseconds (default 30_000, live tests 120_000)
        #[arg(long)]
        timeout_ms: Option<u64>,
        /// Deadline for the entire request, including project loading
        #[arg(long, value_name = "MS")]
        request_timeout_ms: Option<u64>,
        /// Path to write JUnit XML report
        #[arg(long)]
        junit_out: Option<String>,
        /// Path to write Cobertura XML coverage report
        #[arg(long)]
        cobertura_out: Option<String>,
        /// Filter by method name (case-insensitive, * matches any text)
        #[arg(long)]
        filter: Option<String>,
        /// Collect dynamic (executed-line) coverage on interpreter-routed tests.
        /// Surfaces per-file executed lines in the result and, with
        /// --cobertura-out, writes a dynamic-mode Cobertura doc instead of static.
        #[arg(long)]
        coverage: bool,
        /// Named launch config of a live run (defaults to first)
        #[arg(long, requires = "live")]
        config: Option<String>,
        #[command(flatten)]
        live: LiveArgs,
    },
    /// Generate an AL object scaffold (page, report, test)
    Generate {
        /// Object kind: page, report, test
        kind: String,
        /// Object ID. Default: the first free ID of this kind in the
        /// project's app.json idRanges
        #[arg(long)]
        id: Option<i64>,
        /// Object name
        #[arg(long, default_value = "NewObject")]
        name: String,
        /// Source table name (required for page/report)
        #[arg(long, required_if_eq_any = [("kind", "page"), ("kind", "report")])]
        table: Option<String>,
        /// Page type: List, Card, Document (for page kind)
        #[arg(long)]
        page_type: Option<String>,
        /// Subject codeunit name (for test kind)
        #[arg(long)]
        subject: Option<String>,
    },
    /// Show obsolescence timeline (deprecated symbols)
    Obsolete {
        /// Instead of every pending obsoletion in the loaded packages, list
        /// the calls in this workspace to procedures that are obsolete
        #[arg(long)]
        used: bool,
    },
    /// Audit DataClassification on table fields
    #[command(name = "audit-data")]
    AuditData,
    /// Audit permission set coverage
    #[command(name = "permission-audit")]
    PermissionAudit,
    /// Show full dependency graph
    #[command(name = "deps-graph")]
    DepsGraph {
        /// Output format: json (default) or dot
        #[arg(short, long, default_value = "json")]
        format: String,
    },
    /// Detect breaking API changes against an earlier .app.
    /// Prompts in a terminal. Scripts and JSON output require --baseline-app.
    Breaking {
        /// Previous published `.app` to diff the current workspace against.
        #[arg(long)]
        baseline_app: Option<String>,
    },
    /// Compare two versions of a dependency and list the changes this
    /// workspace's code uses
    #[command(
        name = "package-diff",
        after_help = "\
Examples:
  al-explorer package-diff \".alpackages/old/Microsoft_Base Application_25.0.app\" \".alpackages/Microsoft_Base Application_26.0.app\"
  al-explorer package-diff old.app new.app --all --json"
    )]
    PackageDiff {
        /// The version the workspace was written against (.app path)
        from: String,
        /// The version to move to (.app path)
        to: String,
        /// Also list the changes nothing in the workspace uses
        #[arg(long)]
        all: bool,
    },
    /// Run architecture lint rules
    #[command(name = "arch-lint")]
    ArchLint,
    /// Run native semantic workspace checks (no .NET bridge): duplicate object
    /// IDs, IDs outside app.json idRanges, duplicate object names. Emits AL-NC*
    /// codes — distinct from the Microsoft analyzers (CodeCop/AppSourceCop/etc.),
    /// which still run via the compiler bridge.
    #[command(
        name = "native-check",
        after_help = "\
Examples:
  al-explorer native-check
  al-explorer native-check --json"
    )]
    NativeCheck,
    /// Report the next free object ID, table field number or enum value
    /// ordinal inside the idRanges declared in app.json. Counts every object
    /// in the workspace, including the second and later objects in a
    /// multi-object file, and the dependency package objects inside the same
    /// range. An exhausted range is an error naming the range.
    #[command(
        name = "free-ids",
        after_help = "\
Examples:
  al-explorer free-ids
  al-explorer free-ids --kind table
  al-explorer free-ids --kind codeunit --count 5
  al-explorer free-ids --object \"Customer Ext\"
  al-explorer free-ids --json --kind page"
    )]
    FreeIds {
        /// Object kind to allocate an ID for (table, page, codeunit, report,
        /// query, xmlport, enum, tableextension, pageextension, permissionset,
        /// ...). Omit for a summary of every kind in use.
        #[arg(long)]
        kind: Option<String>,
        /// Table, table extension, enum or enum extension whose next free
        /// field number or enum ordinal is wanted. Takes precedence over
        /// --kind, which then only disambiguates a shared name.
        #[arg(long)]
        object: Option<String>,
        /// How many free numbers to return, in ascending order (1 to 100).
        #[arg(long, default_value = "1")]
        count: u32,
        /// Add the full used-number list. Off by default so the answer stays
        /// a few hundred bytes.
        #[arg(long)]
        include_used: bool,
    },
    /// Find duplicate code blocks
    Duplicates {
        /// Minimum token count to consider a block
        #[arg(long, default_value = "20")]
        min_tokens: usize,
        /// Minimum similarity ratio (0.0-1.0)
        #[arg(long, default_value = "0.8")]
        min_similarity: f32,
    },
    /// Generate an upgrade analysis report against an earlier .app.
    /// Prompts in a terminal. Scripts and JSON output require --baseline-app.
    Upgrade {
        /// Previous published `.app` to diff the current workspace against.
        #[arg(long)]
        baseline_app: Option<String>,
    },
    /// Get profiler optimization hints
    ProfilerHints {
        /// Hotspot procedure names
        #[arg(num_args = 0..)]
        hotspots: Vec<String>,
    },
    /// Sort AL object members (var, triggers, procedures) in canonical order
    #[command(
        name = "sort-members",
        after_help = "\
Examples:
  al-explorer sort-members src/Customer.al
  al-explorer sort-members src/Customer.al --dry-run
  al-explorer sort-members --all --dry-run"
    )]
    SortMembers {
        /// File to sort. Use --all for the project
        #[arg(conflicts_with = "all", required_unless_present = "all")]
        file: Option<String>,
        /// Sort all .al files in the workspace
        #[arg(long)]
        all: bool,
        /// Preview changes without writing
        #[arg(long)]
        dry_run: bool,
    },
    /// Rename every .al file of the project to the TypeId.Name.al convention (Codeunit50100.MyCodeunit.al)
    #[command(name = "organize-files")]
    OrganizeFiles {
        /// Preview renames without applying
        #[arg(long)]
        dry_run: bool,
    },
    /// Let this project's own files supply settings that load code, run
    /// programs or receive Business Central credentials
    #[command(after_help = "\
Settings in .vscode/settings.json, .zed/settings.json and .vscode/launch.json ship
inside the repository. Analyzer assemblies, raw alc switches, probing paths, package
feeds and Business Central servers are ignored until the project is trusted.

Run this yourself, in a terminal. It asks before it writes, and it reads the answer
from the terminal rather than from stdin, so a task, a hook, a skill or an agent's
shell cannot answer for you.

Examples:
  al-explorer trust --show
  al-explorer trust
  al-explorer trust --revoke ~/src/SomeApp

A CI job a person set up passes --yes with --root and --digest. The digest is the
one a person read with --show, so a commit that changes a privileged value fails the
job instead of being trusted.

See Docs/features/project-trust.md.")]
    Trust {
        /// Project directory (default: current dir)
        project: Option<String>,
        /// List the settings that need trust and the current state
        #[arg(long, conflicts_with = "revoke")]
        show: bool,
        /// Remove this project from the trusted list
        #[arg(long)]
        revoke: bool,
        /// Answer the confirmation, for CI. Needs --root and --digest
        #[arg(long, requires_all = ["root", "digest"], conflicts_with_all = ["show", "revoke"])]
        yes: bool,
        /// The project --yes applies to, spelled out
        #[arg(long, value_name = "PATH")]
        root: Option<String>,
        /// The digest --yes records, as `trust --show` printed it
        #[arg(long, value_name = "SHA256")]
        digest: Option<String>,
    },
}

impl Cli {
    // Clap propagates a global value to every level with that argument ID,
    // including a local option of the same name. These commands use it for
    // something else. Do not also apply it to the entire request or output.
    pub(super) fn request_timeout_ms(&self) -> Option<u64> {
        match &self.command {
            Commands::TestMutate {
                request_timeout_ms, ..
            }
            | Commands::TestRunAll {
                request_timeout_ms, ..
            } => *request_timeout_ms,
            _ => self.timeout_ms,
        }
    }

    pub(super) fn projection_fields(&self) -> &[String] {
        match &self.command {
            Commands::Snapshot {
                subcmd: SnapshotCommands::Show { .. },
            } => &[],
            _ => &self.fields,
        }
    }
}

#[cfg(test)]
mod clap_wiring_tests {
    use super::{Cli, Commands};
    use clap::Parser;

    /// clap's own dependency graph is exercised through `try_parse_from` so a
    /// future edit that loosens `requires`/`conflicts_with` is caught here
    /// rather than only by a user hitting undefined filtering behavior at
    /// runtime.
    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        let mut full = vec!["al-explorer"];
        full.extend_from_slice(args);
        Cli::try_parse_from(full)
    }

    #[test]
    fn source_dirs_are_scoped_to_field_journey() {
        let cli = parse(&[
            "field-journey",
            "Dispatch.al",
            "8",
            "18",
            "--source-dir",
            "App",
            "Card.al",
            "--source-dir",
            "Shared",
            "List.al",
        ])
        .unwrap();
        let Commands::FieldJourney {
            sources,
            source_dirs,
            ..
        } = cli.command
        else {
            panic!("expected field-journey");
        };
        assert_eq!(
            sources,
            ["Card.al", "List.al"].map(std::path::PathBuf::from)
        );
        assert_eq!(source_dirs, ["App", "Shared"].map(std::path::PathBuf::from));
        assert!(parse(&["field-journey", "Dispatch.al", "8", "18", "--source-dir"]).is_err());
        assert!(
            parse(&[
                "references",
                "Dispatch.al",
                "8",
                "18",
                "--source-dir",
                "App"
            ])
            .is_err()
        );
    }

    #[test]
    fn dead_code_include_package_is_opt_in() {
        assert!(matches!(
            parse(&["dead-code"]).unwrap().command,
            Commands::DeadCode {
                include_package: None
            }
        ));
        let cli = parse(&["dead-code", "--include-package", "Dependency Source"]).unwrap();
        assert!(
            matches!(cli.command, Commands::DeadCode { include_package: Some(name) } if name == "Dependency Source")
        );
        assert!(
            parse(&[
                "dead-code",
                "--include-package",
                "A",
                "--include-package",
                "B"
            ])
            .is_err()
        );
    }

    #[test]
    fn references_include_package_is_opt_in() {
        let cli = parse(&["references", "Caller.al", "3", "7"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::References {
                include_package: None,
                ..
            }
        ));
        let cli = parse(&[
            "references",
            "Caller.al",
            "3",
            "7",
            "--include-package",
            "Base Application",
        ])
        .unwrap();
        assert!(
            matches!(cli.command, Commands::References { include_package: Some(name), .. } if name == "Base Application")
        );
        assert!(
            parse(&[
                "rename",
                "Caller.al",
                "3",
                "7",
                "NewName",
                "--include-package",
                "Base Application"
            ])
            .is_err()
        );
    }

    #[test]
    fn request_deadlines_are_independent_of_each_test_or_variant() {
        for command in ["test-run-all", "test-mutate"] {
            let local = parse(&[command, "--timeout-ms", "10"]).unwrap();
            assert_eq!(local.request_timeout_ms(), None);
            let both = parse(&[
                command,
                "--timeout-ms",
                "10",
                "--request-timeout-ms",
                "5000",
            ])
            .unwrap();
            assert_eq!(both.request_timeout_ms(), Some(5000));
            assert!(matches!(
                both.command,
                Commands::TestRunAll {
                    timeout_ms: Some(10),
                    ..
                } | Commands::TestMutate {
                    timeout_ms: Some(10),
                    ..
                }
            ));
        }
        assert_eq!(
            parse(&["diag", "--timeout-ms", "42"])
                .unwrap()
                .request_timeout_ms(),
            Some(42)
        );
    }

    #[test]
    fn test_selections_are_explicit() {
        assert!(parse(&["test-mutate"]).is_ok());
        assert!(parse(&["test-mutate", "--files"]).is_err());
        assert!(parse(&["test-mutate", "--files", "Sales Order.al"]).is_ok());
        for command in [&["test-run", "50101"][..], &["test-run-all"]] {
            assert!(parse(&[command, &["--config", "Sandbox"]].concat()).is_err());
            assert!(parse(&[command, &["--config", "Sandbox", "--live"]].concat()).is_ok());
        }
    }

    #[test]
    fn debug_context_accepts_a_leading_hyphen() {
        let cli = parse(&["test-run", "98103", "--live", "--debug-context", "-id@node"]).unwrap();
        assert!(
            matches!(cli.command, Commands::TestRun { debug_context: Some(id), .. } if id == "-id@node")
        );
    }

    #[test]
    fn profile_start_takes_config_tenant_and_interval() {
        use super::super::ProfileCommands as P;
        let cli = parse(&[
            "--tenant",
            "1b7a9471-d313-4aa4-99e8-7a6c762c8e7d",
            "profile",
            "start",
            "--config",
            "Attach: CDX Sandbox",
            "--break-on-next",
            "WebServiceClient",
            "--interval",
            "50",
        ])
        .expect("profile start parses");
        assert_eq!(
            cli.tenant.as_deref(),
            Some("1b7a9471-d313-4aa4-99e8-7a6c762c8e7d")
        );
        match cli.command {
            Commands::Profile {
                subcmd:
                    P::Start {
                        config,
                        break_on_next,
                        interval,
                        ..
                    },
            } => {
                assert_eq!(config.as_deref(), Some("Attach: CDX Sandbox"));
                assert_eq!(break_on_next, "WebServiceClient");
                assert_eq!(interval, Some(50));
            }
            _ => panic!("expected profile start"),
        }
        assert!(parse(&["profile", "start", "--interval", "7"]).is_err());
    }

    #[test]
    fn snapshot_subcommands_parse() {
        use super::super::SnapshotCommands as S;
        let cli = parse(&[
            "snapshot",
            "start",
            "--config",
            "Live",
            "--snap",
            "codeunit:80:12",
            "--snap",
            "src/A.al:9?x > 1",
            "--break-on-next",
            "WebClient",
            "--user",
            "ALICE",
            "--session-id",
            "5",
            "--verbosity",
            "snappoint",
            "--allow-production",
        ])
        .expect("start parses");
        match cli.command {
            Commands::Snapshot {
                subcmd:
                    S::Start {
                        config,
                        snap,
                        break_on_next,
                        user,
                        session_id,
                        verbosity,
                        allow_production,
                    },
            } => {
                assert_eq!(config.as_deref(), Some("Live"));
                assert_eq!(snap, ["codeunit:80:12", "src/A.al:9?x > 1"]);
                assert_eq!(break_on_next, "WebClient");
                assert_eq!(user.as_deref(), Some("ALICE"));
                assert_eq!(session_id, Some(5));
                assert_eq!(verbosity.as_deref(), Some("snappoint"));
                assert!(allow_production);
            }
            _ => panic!("expected snapshot start"),
        }

        let cli = parse(&["snapshot", "start", "--break-on-next", "WebClient"])
            .expect("start without --config parses");
        assert!(matches!(
            cli.command,
            Commands::Snapshot {
                subcmd: S::Start { config: None, .. }
            }
        ));

        let cli = parse(&["snapshot", "status", "--context", "g"]).unwrap();
        assert!(
            matches!(cli.command, Commands::Snapshot { subcmd: S::Status { context, allow_production } }
            if context.as_deref() == Some("g") && !allow_production)
        );
        let cli = parse(&["snapshot", "status", "--allow-production"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Snapshot {
                subcmd: S::Status {
                    allow_production: true,
                    ..
                }
            }
        ));
        let cli = parse(&["snapshot", "finish", "--out", "caps"]).unwrap();
        assert!(
            matches!(cli.command, Commands::Snapshot { subcmd: S::Finish { context, out, wait_started: None, after: None, allow_production } }
            if context.is_none() && out.as_deref() == Some("caps") && !allow_production)
        );
        let wait = |args: &[&str]| parse(&[&["snapshot", "finish"], args].concat());
        let cli = wait(&["--wait-started", "60", "--after", "8"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Snapshot {
                subcmd: S::Finish {
                    wait_started: Some(60),
                    after: Some(8),
                    ..
                }
            }
        ));
        for refused in [
            &["--after", "8"][..],
            &["--wait-started", "0"],
            &["--wait-started", "1801"],
            &["--wait-started", "60", "--after", "541"],
        ] {
            assert!(wait(refused).is_err(), "{refused:?}");
        }
        let cli = parse(&["snapshot", "finish", "--allow-production"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Snapshot {
                subcmd: S::Finish {
                    allow_production: true,
                    ..
                }
            }
        ));
        let cli = parse(&["snapshot", "list"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Snapshot { subcmd: S::List }
        ));
        let cli = parse(&[
            "snapshot",
            "show",
            "a.zip",
            "--vars",
            "Rec,Cust",
            "--fields",
            "No.,Lot No.",
            "--stop",
            "2",
            "--json",
        ])
        .unwrap();
        assert!(cli.json);
        assert!(
            matches!(cli.command, Commands::Snapshot { subcmd: S::Show { zip, vars, fields, stop } }
            if zip == "a.zip" && vars.as_deref() == Some("Rec,Cust")
                && fields == ["No.", "Lot No."] && stop == Some(2))
        );
    }

    #[test]
    fn snapshot_start_requires_break_on_next_and_config_and_snaps_are_optional_and_download_is_gone()
     {
        assert!(parse(&["snapshot", "start", "--config", "L", "--snap", "a.al:1"]).is_err());
        // Snappoints are optional: SnapPoint also records an exception.
        assert!(
            parse(&[
                "snapshot",
                "start",
                "--config",
                "L",
                "--break-on-next",
                "WebClient"
            ])
            .is_ok()
        );
        assert!(
            parse(&[
                "snapshot",
                "start",
                "--config",
                "L",
                "--snap",
                "a.al:1",
                "--break-on-next",
                "Sometimes"
            ])
            .is_err()
        );
        assert!(
            parse(&[
                "snapshot",
                "start",
                "--snap",
                "a.al:1",
                "--break-on-next",
                "WebClient"
            ])
            .is_ok(),
            "--config is optional, the daemon picks the first configuration"
        );
        assert!(parse(&["snapshot", "download", "id"]).is_err());
    }

    /// Object names come from a dependency `.app`, so an agent puts arbitrary
    /// text here. `--` keeps a name that starts with `-` a name.
    #[test]
    fn a_name_after_the_separator_is_a_name() {
        let cli = parse(&["search", "--", "-x"]).expect("-- must end option parsing");
        assert!(matches!(cli.command, Commands::Search { query } if query == "-x"));

        let cli = parse(&["source", "--list-procedures", "--", "--weird"])
            .expect("flags before --, name after");
        assert!(
            matches!(cli.command, Commands::Source { name, list_procedures, .. }
            if name == "--weird" && list_procedures)
        );
    }

    /// `composed` takes one argument as a name and two as kind then name, so a
    /// name that could pass for a kind is ambiguous. `--name` settles it.
    #[test]
    fn composed_takes_a_name_through_a_flag() {
        let cli = parse(&["composed", "--name", "table"]).expect("--name alone is a name");
        assert!(matches!(
            cli.command,
            Commands::Composed { kind: None, name: Some(name), .. } if name == "table"
        ));

        let cli = parse(&["composed", "table", "--name", "Item"]).expect("kind plus --name");
        assert!(matches!(
            cli.command,
            Commands::Composed { kind: Some(kind), name: Some(name), .. }
                if kind == "table" && name == "Item"
        ));

        assert!(
            parse(&["composed", "table", "Item", "--name", "Item"]).is_err(),
            "the positional name and --name must not both be given"
        );
        assert!(parse(&["composed"]).is_err(), "a name is required");
    }

    #[test]
    fn test_results_method_without_codeunit_is_rejected() {
        assert!(
            parse(&["test-results", "--method", "MyTest"]).is_err(),
            "--method without --codeunit must be a clap parse error"
        );
    }

    #[test]
    fn test_results_method_with_codeunit_is_accepted() {
        let cli = parse(&["test-results", "--codeunit", "50100", "--method", "MyTest"])
            .expect("--method with --codeunit must parse");
        match cli.command {
            Commands::TestResults { codeunit, method } => {
                assert_eq!(codeunit, Some(50100));
                assert_eq!(method.as_deref(), Some("MyTest"));
            }
            _ => panic!("expected TestResults, got a different command"),
        }
    }

    #[test]
    fn test_results_codeunit_alone_is_accepted() {
        assert!(parse(&["test-results", "--codeunit", "50100"]).is_ok());
    }

    #[test]
    fn format_file_and_all_conflict() {
        assert!(
            parse(&["format", "Foo.al", "--all"]).is_err(),
            "a positional file together with --all must be a clap conflict"
        );
    }

    #[test]
    fn format_stdin_and_all_conflict() {
        assert!(
            parse(&["format", "--stdin", "--all"]).is_err(),
            "--stdin together with --all must be a clap conflict"
        );
    }

    #[test]
    fn format_file_and_stdin_conflict() {
        assert!(
            parse(&["format", "Foo.al", "--stdin"]).is_err(),
            "a positional file together with --stdin must be a clap conflict"
        );
    }

    #[test]
    fn format_file_alone_is_accepted() {
        assert!(parse(&["format", "Foo.al"]).is_ok());
    }

    #[test]
    fn format_stdin_alone_is_accepted() {
        assert!(parse(&["format", "--stdin"]).is_ok());
    }

    #[test]
    fn format_all_alone_is_accepted() {
        assert!(parse(&["format", "--all"]).is_ok());
    }

    /// A `--help` example is copied into a shell, so it has to start with the
    /// name the binary is installed under. Most of them said `al`.
    #[test]
    fn every_help_example_starts_with_the_binary_name() {
        use clap::CommandFactory;
        let root = Cli::command();
        let binary = root.get_name().to_string();
        let mut commands = vec![&root];
        let mut wrong = Vec::new();
        while let Some(command) = commands.pop() {
            commands.extend(command.get_subcommands());
            let Some(help) = command.get_after_help() else {
                continue;
            };
            let help = help.to_string();
            let examples = help
                .lines()
                .skip_while(|line| *line != "Examples:")
                .skip(1)
                .take_while(|line| !line.trim().is_empty());
            for example in examples {
                if example.split_whitespace().next() != Some(binary.as_str()) {
                    wrong.push(format!("{}: {example}", command.get_name()));
                }
            }
        }
        assert!(
            wrong.is_empty(),
            "examples that do not start with {binary}:\n{}",
            wrong.join("\n")
        );
    }

    /// fish loads a completion file named after the command it completes, so
    /// `al.fish` was never read for `al-explorer`.
    #[test]
    fn the_fish_completion_example_writes_the_file_fish_loads() {
        use clap::CommandFactory;
        let root = Cli::command();
        let help = root
            .find_subcommand("generate-completions")
            .and_then(|command| command.get_after_help())
            .expect("generate-completions has examples")
            .to_string();
        let expected = format!("~/.config/fish/completions/{}.fish", root.get_name());
        assert!(help.contains(&expected), "{help}");
    }
}
