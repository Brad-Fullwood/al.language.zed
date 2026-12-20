//! Nested `clap` subcommand groups for the al-explorer CLI.
//!
//! Split out of `cli/mod.rs` so the top-level `Commands` enum and the command
//! routing stay readable. Re-exported from `cli` (`pub use subcommands::*;`),
//! so existing `crate::cli::DebugCommands` / `super::super::XlfCommands` paths
//! keep resolving.

use clap::Subcommand;

#[derive(Subcommand)]
pub enum TestSnapshotCommands {
    /// Run one test on the Business Central server of the launch configuration and save the variables at each breakpoint it stops on.
    Capture {
        /// Test codeunit object ID
        codeunit: i32,
        /// Test codeunit object name
        codeunit_name: String,
        /// Exact name of the test method
        method: String,
        /// BC runtime version recorded in snapshot metadata
        #[arg(long)]
        bc_version: String,
        /// Breakpoint as FILE:LINE; repeat for multiple capture points
        #[arg(long = "breakpoint", required = true)]
        breakpoints: Vec<String>,
        /// Snapshot output path (must stay inside the project)
        #[arg(long)]
        output: String,
        /// Named launch configuration (uses first config if omitted)
        #[arg(long)]
        config: Option<String>,
        /// Allow a Production environment
        #[arg(long = "allow-production")]
        allow_production: bool,
        /// Company the test runs in (default: startupCompany of the launch
        /// configuration, else the server's default company)
        #[arg(long)]
        company: Option<String>,
        /// Capture timeout in milliseconds
        #[arg(long)]
        timeout_ms: Option<u64>,
    },
    /// Validate a snapshot file and show its metadata.
    Validate {
        /// Path to the .snap.json file
        path: String,
    },
    /// Run the test of a snapshot again on the Business Central server of the launch configuration and compare the variables.
    Replay {
        /// Path to the baseline .snap.json file
        path: String,
        /// Current BC runtime version; compared with the baseline metadata
        #[arg(long)]
        bc_version: String,
        /// Named launch configuration (uses first config if omitted)
        #[arg(long)]
        config: Option<String>,
        /// Allow a Production environment
        #[arg(long = "allow-production")]
        allow_production: bool,
        /// Company the test runs in (default: startupCompany of the launch
        /// configuration, else the server's default company)
        #[arg(long)]
        company: Option<String>,
        /// Replay timeout in milliseconds
        #[arg(long)]
        timeout_ms: Option<u64>,
    },
    /// Compare two snapshot files and show field-level divergences.
    Diff {
        /// Path to baseline snapshot A
        a: String,
        /// Path to actual snapshot B
        b: String,
    },
}

#[derive(Subcommand)]
pub enum DebugCommands {
    /// Start a debug session against the published app
    Start {
        /// Launch configuration name (uses first config if omitted)
        #[arg(long)]
        config: Option<String>,
    },
    /// Set a breakpoint in a file
    Breakpoint {
        /// Source file path
        file: String,
        /// Line number (1-based)
        line: u32,
        /// Optional conditional expression
        #[arg(long)]
        condition: Option<String>,
    },
    /// Show current debug state
    State,
    /// Evaluate an expression at the current frame
    Eval {
        /// Expression to evaluate
        expr: String,
    },
    /// Continue execution until the next breakpoint
    Continue,
    /// Step execution
    Step {
        /// Step type: over, into, out (default: over)
        #[arg(default_value = "over")]
        step_type: String,
    },
    /// Show breakpoint hit history
    History {
        /// Filter by variable name
        #[arg(long)]
        var: Option<String>,
    },
    /// Stop the debug session
    Stop {
        /// Remove the session even when Business Central does not answer the
        /// stop within 2 seconds or refuses it
        #[arg(long)]
        forget: bool,
    },
}

#[derive(Subcommand)]
pub enum SnapshotCommands {
    /// Start a snapshot debugger session with snappoints for the next matching session
    Start {
        /// Name of the launch.json configuration to debug. Default: the first one.
        #[arg(long)]
        config: Option<String>,
        /// Snappoint: `<type>:<id|name>:<line>[?condition]` or `<file>:<line>[?condition]`.
        /// Quote a name with double quotes when it has a space, colon, `/`, `\`, `?`, `"`
        /// or an `.al` ending. Write each `"` inside the quotes as `""`, for example
        /// `table:"G/L Account":42` or `table:"My ""X"" Table":3`. In the object
        /// form the line is counted in the object's own unit, as `snapshot show`
        /// prints it. In the file form it is the file's line.
        /// Repeat for several snappoints. Optional: the default SnapPoint
        /// verbosity also records a method context that holds an exception.
        #[arg(long = "snap")]
        snap: Vec<String>,
        /// Client type whose next session is captured
        #[arg(long = "break-on-next", required = true,
            value_parser = ["WebClient", "WebServiceClient", "Background", "ClientService"])]
        break_on_next: String,
        /// User to capture, as a user security id (GUID) or a user name
        #[arg(long)]
        user: Option<String>,
        /// Capture one session by its session id
        #[arg(long = "session-id")]
        session_id: Option<i64>,
        /// How much the snapshot records (default snappoint)
        #[arg(long, value_parser = ["snappoint", "full"])]
        verbosity: Option<String>,
        /// Allow a Production environment
        #[arg(long = "allow-production")]
        allow_production: bool,
    },
    /// Show the status of a started snapshot session
    Status {
        /// Debugging context (GUID). Default: the newest unfinished snapshot session of this project.
        #[arg(long)]
        context: Option<String>,

        /// Allow a Production environment
        #[arg(long = "allow-production")]
        allow_production: bool,
    },
    /// Finish a snapshot session and save the snapshot zip
    ///
    /// Business Central drops a web service capture when the captured request
    /// ends. For one, run `finish --wait-started <SECONDS>` first and send the
    /// request while it waits.
    Finish {
        /// Debugging context (GUID). Default: the newest unfinished snapshot session of this project.
        #[arg(long)]
        context: Option<String>,
        /// Folder for the zip, inside the project. Default: `.snapshots`.
        #[arg(long)]
        out: Option<String>,
        /// Wait up to this many seconds for a session to start, then finish while it runs
        #[arg(long = "wait-started", value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(1..=1800))]
        wait_started: Option<u64>,
        /// Seconds to record after the session started (default 5). Each stop takes the server about 2 s.
        #[arg(long, value_name = "SECONDS", requires = "wait_started", value_parser = clap::value_parser!(u64).range(0..=540))]
        after: Option<u64>,

        /// Allow a Production environment
        #[arg(long = "allow-production")]
        allow_production: bool,
    },
    /// List the snapshot sessions started from this machine
    List,
    /// Print the call stack and variables at each stop of a snapshot zip (add --json for JSON)
    Show {
        /// Path to the snapshot zip
        zip: String,
        /// Variables to print, comma separated (default: all)
        #[arg(long)]
        vars: Option<String>,
        /// Record fields to print in text mode, comma separated (for example "No.,Lot No.")
        #[arg(long, value_delimiter = ',')]
        fields: Vec<String>,
        /// Print only this stop (1-based)
        #[arg(long)]
        stop: Option<u32>,
    },
}

#[derive(Subcommand)]
pub enum ProfileCommands {
    /// Attach a profiling session for the next matching session (snapshot debugger, ExecutionContext Profiling)
    Start {
        /// Name of the launch.json configuration to profile. Default: the first one.
        #[arg(long)]
        config: Option<String>,
        /// Client type whose next session is profiled
        #[arg(long = "break-on-next", default_value = "WebClient",
            value_parser = ["WebClient", "WebServiceClient", "Background", "ClientService"])]
        break_on_next: String,
        /// Profile kind. Sampling needs snapshot API 3.0 and gives a .alcpuprofile.
        /// Instrumentation gives a snapshot zip that `snapshot show` reads and `analyze` does not.
        #[arg(long, default_value = "sampling", value_parser = ["sampling", "instrumentation"])]
        kind: String,
        /// Sampling interval in milliseconds: 50, 100 or 150 (the daemon rejects other values)
        #[arg(long, value_parser = clap::value_parser!(u64).range(50..=150))]
        interval: Option<u64>,
        /// User to profile, as a user security id (GUID) or a user name
        #[arg(long)]
        user: Option<String>,
        /// Profile one session by its session id
        #[arg(long = "session-id")]
        session_id: Option<i64>,
        /// Allow a Production environment
        #[arg(long = "allow-production")]
        allow_production: bool,
    },
    /// Show the status of a started profiling session
    Status {
        /// Debugging context (GUID). Default: the newest unfinished profiling session of this project.
        #[arg(long)]
        context: Option<String>,
        /// Allow a Production environment
        #[arg(long = "allow-production")]
        allow_production: bool,
    },
    /// Finish the profiling session, save the zip and extract the .alcpuprofile
    Stop {
        /// Debugging context (GUID). Default: the newest unfinished profiling session of this project.
        #[arg(long)]
        context: Option<String>,
        /// Folder for the files, inside the project. Default: `.snapshots`.
        #[arg(long)]
        out: Option<String>,
        /// Allow a Production environment
        #[arg(long = "allow-production")]
        allow_production: bool,
    },
    /// Parse a .alcpuprofile file and show hotspots. Exits with code 1 when the profile is empty or not readable.
    Analyze {
        /// Path to the .alcpuprofile file
        path: String,
        /// Number of top hotspots to display
        #[arg(short, long, default_value = "20")]
        top: usize,
    },
}

#[derive(Subcommand)]
pub enum XlfCommands {
    /// Generate a .g.xlf file from workspace AL source (captions, tooltips, labels)
    Generate {
        /// Project directory (default: current dir)
        #[arg(short, long)]
        project: Option<String>,
    },
    /// Refresh a language .xlf against the generated .g.xlf
    Refresh {
        /// Path to the language-specific .xlf file to update
        xlf: String,
        /// Path to the generated .g.xlf (auto-detected if omitted)
        #[arg(long)]
        generated: Option<String>,
    },
    /// List all untranslated texts in a .xlf file
    Untranslated {
        /// Path to the .xlf file to scan
        xlf: String,
    },
    /// Suggest translations from base app symbols for untranslated texts
    Suggest {
        /// Path to the .xlf file to scan for untranslated texts
        xlf: String,
    },
}
