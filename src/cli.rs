use clap::{
    Args, CommandFactory, Parser, Subcommand,
    builder::{PossibleValuesParser, TypedValueParser},
    error::{ContextKind, ContextValue, ErrorKind},
};
use jiff::{Timestamp, civil, fmt::temporal::DateTimeParser, tz::TimeZone};
use serde::Serialize;
use slimetrail::{
    Admission, Agent, Archived, BuildPolicy, CaseMode, Context, Coverage, Diagnostic, Entry,
    EntryFilter, EntryWindow, Envelope, Error, Exclusions, Filter, ForgetOptions, JobEstimate,
    Kind, Observer, QuerySet, ReadMode, ReadOptions, ReadPage, RefreshOptions, Result, Scope,
    SearchMode, SearchOptions, Session, SessionKey, Sort, TailOptions, TailResult, TimelineOptions,
    api::{search_for_display, validate_search_limits},
    config,
    dto::{
        EntryDto, ReadDataDto, SearchDataDto, SearchHitDtoWithSnippets, SessionDto,
        SessionsDataDto, TimelineDataDto,
    },
    entries, forget, forget_check, read, refresh, resolve_roots, search, sessions, tail_with,
    timeline,
};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs::File,
    io::{self, BufRead, BufReader, IsTerminal, Read, Write},
    ops::ControlFlow,
    path::{Path, PathBuf},
    time::Duration,
};

mod progress;
mod prompt;
mod search_text;
mod search_worker;

const INTERACTIVE_BUILD_MS: u64 = 120_000;
const BATCH_BUILD_MS: u64 = 20_000;
const FORGET_WAIT: Duration = Duration::from_secs(60);
const FORGET_CHECK_WAIT: Duration = Duration::from_secs(5);
const PATTERN_FILE_BYTES: usize = 16 * (1 << 20);
const PATTERN_LINE_BYTES: usize = 64 * (1 << 10);

struct Terminal<'a> {
    tty: bool,
    stderr: bool,
    stdout: bool,
    input: &'a mut dyn BufRead,
    prompt: &'a mut dyn Write,
}

struct Gate<'a> {
    config: config::Config,
    path: PathBuf,
    terminal: Terminal<'a>,
}

#[derive(Parser)]
#[command(version, about = "Read-only search across local coding-agent sessions")]
struct Cli {
    #[command(flatten)]
    common: Common,
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct Common {
    #[arg(long, global = true, default_value = "text", value_parser = ["text", "json"])]
    format: String,
    #[arg(long, global = true)]
    index_dir: Option<PathBuf>,
    #[arg(long, global = true)]
    time_zone: Option<String>,
    #[arg(long, global = true)]
    cwd: Option<PathBuf>,
    #[arg(long, global = true, default_value = "siblings", value_parser = ["current", "siblings", "subtree", "all"])]
    scope: String,
    #[arg(long, global = true)]
    app: Option<String>,
    #[arg(long, global = true)]
    days: Option<u32>,
    #[arg(long, global = true, default_value = "all", value_delimiter = ',', value_parser = ["all", "message", "tool", "meta"])]
    kind: Vec<String>,
    #[arg(
        long,
        global = true,
        value_delimiter = ',',
        value_parser = agent_values(),
        help = "Agents to include, comma-separated or repeated (default: all, or the agents of --session refs); current reads AGENT_HARNESS"
    )]
    agent: Vec<String>,
    #[arg(
        long,
        global = true,
        default_value_t = Archived::Include,
        value_parser = PossibleValuesParser::new(Archived::ALL.map(Archived::as_str)).try_map(|v| v.parse::<Archived>()),
        help = "Include, keep only or leave out archived sessions"
    )]
    archived: Archived,
    #[arg(
        long,
        global = true,
        help = "Only sessions recorded on this git branch"
    )]
    branch: Option<String>,
    #[arg(
        long,
        global = true,
        value_delimiter = ',',
        help = "Only these sessions (agent:id), comma-separated or repeated; ignores --scope, --cwd and --app"
    )]
    session: Vec<SessionKey>,
    #[arg(
        long,
        global = true,
        value_name = "PATH",
        help = "JSON list of sessions and paths to never open, added to exclude_file from the config file"
    )]
    exclude_file: Option<PathBuf>,
}

const CASE_FLAGS: [&str; 3] = ["ignore_case", "case_sensitive", "smart_case"];
const SYNTAX_FLAGS: [&str; 2] = ["fixed_strings", "regex"];

#[derive(Args)]
struct SearchArgs {
    #[arg(
        required_unless_present_any = ["regexp", "file"],
        help = "Pattern to search for (optional with -e or -f)"
    )]
    query: Option<String>,
    #[command(flatten)]
    patterns: PatternArgs,
    #[command(flatten)]
    case: CaseArgs,
    #[command(flatten)]
    syntax: SyntaxArgs,
    #[arg(
        short = 'w',
        long,
        help = "Only count matches bounded by non-word characters"
    )]
    word_regexp: bool,
    #[command(flatten)]
    entry_filter: EntryFilterArgs,
    #[arg(
        short = 'l',
        long,
        help = "Print only the ref of each returned session, capped by --max-results (text output)"
    )]
    refs_only: bool,
    #[arg(
        short,
        long,
        help = "Print uncapped totals for matching sessions and occurrences"
    )]
    count: bool,
    #[arg(
        long,
        value_name = "WHEN",
        value_enum,
        default_value = "auto",
        help = "Highlight text snippets"
    )]
    color: SearchColor,
    #[arg(
        long,
        value_parser = PossibleValuesParser::new(Sort::ALL.map(Sort::as_str)).try_map(|v| v.parse::<Sort>()),
        help = "Order results: score; recent or least-recent by last activity; oldest by first activity; first-match by earliest matching entry (default: recent for text, score for JSON)"
    )]
    sort: Option<Sort>,
    #[arg(long, default_value_t = 50)]
    max_results: usize,
    #[command(flatten)]
    snippets: SnippetArgs,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum SearchColor {
    Auto,
    Always,
    Never,
}

impl SearchColor {
    fn highlights(self, stdout_is_terminal: bool, env: &BTreeMap<String, String>) -> bool {
        match self {
            Self::Auto => {
                stdout_is_terminal
                    && env.get("NO_COLOR").is_none_or(String::is_empty)
                    && env.get("TERM").is_none_or(|term| term != "dumb")
            }
            Self::Always => true,
            Self::Never => false,
        }
    }
}

#[derive(Args)]
struct PatternArgs {
    #[arg(
        short = 'e',
        long,
        value_name = "PATTERN",
        allow_hyphen_values = true,
        help = "Add a pattern (repeatable, literal unless -E)"
    )]
    regexp: Vec<String>,
    #[arg(
        short = 'f',
        long,
        value_name = "PATTERNFILE",
        help = "Read patterns one per line (repeatable, - for stdin)"
    )]
    file: Vec<PathBuf>,
    #[arg(
        long,
        help = "Require every positive pattern to match somewhere in the session"
    )]
    all_match: bool,
    #[arg(
        long,
        value_name = "PATTERN",
        allow_hyphen_values = true,
        help = "Exclude sessions matching this pattern"
    )]
    not: Vec<String>,
}

#[derive(Args)]
struct SnippetArgs {
    #[arg(
        long,
        help = "Include the transcript entry index for each entry snippet"
    )]
    with_locations: bool,
    #[arg(long, default_value_t = 3)]
    max_snippets: usize,
    #[arg(
        long,
        help = "Omit the snippet from the interactive first-match preview"
    )]
    no_preview_snippet: bool,
    #[arg(long, default_value_t = 160)]
    context: usize,
}

#[derive(Args)]
struct EntryFilterArgs {
    #[arg(
        long,
        value_delimiter = ',',
        help = "Match exact entry roles, comma-separated or repeated"
    )]
    role: Vec<String>,
    #[arg(long, help = "Only match non-automated user messages")]
    human_only: bool,
    #[arg(
        long,
        help = "Only match entries at or after this ISO date or datetime"
    )]
    since: Option<String>,
    #[arg(
        long,
        help = "Only match entries before this ISO datetime or through this ISO date"
    )]
    until: Option<String>,
}

impl EntryFilterArgs {
    fn resolve(&self, time_zone: &str) -> Result<EntryFilter> {
        let bound = |value: Option<&str>, until| {
            value
                .map(|value| search_boundary(value, until, &TimeZone::get(time_zone)?))
                .transpose()
        };
        Ok(EntryFilter {
            roles: self.role.iter().cloned().collect(),
            human_only: self.human_only,
            since: bound(self.since.as_deref(), false)?,
            until: bound(self.until.as_deref(), true)?,
        })
    }
}

#[derive(Clone, Copy)]
enum SearchFormat {
    Json,
    Text { highlight: bool },
}

#[derive(Args)]
struct CaseArgs {
    #[arg(
        short = 'i',
        long,
        overrides_with_all = CASE_FLAGS,
        help = "Match case-insensitively"
    )]
    ignore_case: bool,
    #[arg(
        short = 's',
        long,
        overrides_with_all = CASE_FLAGS,
        help = "Match case-sensitively"
    )]
    case_sensitive: bool,
    #[arg(
        short = 'S',
        long,
        overrides_with_all = CASE_FLAGS,
        help = "Match case-sensitively only if the query has an uppercase letter (default)"
    )]
    smart_case: bool,
}

impl CaseArgs {
    const fn mode(&self) -> CaseMode {
        if self.ignore_case {
            CaseMode::Insensitive
        } else if self.case_sensitive {
            CaseMode::Sensitive
        } else {
            CaseMode::Smart
        }
    }
}

#[derive(Args)]
struct SyntaxArgs {
    #[arg(
        short = 'F',
        long,
        overrides_with_all = SYNTAX_FLAGS,
        help = "Treat the query as a literal string (default)"
    )]
    fixed_strings: bool,
    #[arg(
        short = 'E',
        long,
        overrides_with_all = SYNTAX_FLAGS,
        help = "Treat the query as a regular expression"
    )]
    regex: bool,
}

#[derive(Subcommand)]
enum Command {
    #[command(hide = true)]
    RefreshSearchIndex { directory: PathBuf },
    #[command(about = "Search session titles and entries")]
    Search(SearchArgs),
    #[command(about = "Read a session transcript")]
    Read {
        session: SessionKey,
        #[arg(long, value_parser = ["lite", "full", "log"], help = "Transcript detail (default: lite, or log with --around-entry)")]
        mode: Option<String>,
        #[arg(
            long,
            value_name = "INDEX",
            help = "Read a window around this zero-based entry index"
        )]
        around_entry: Option<u64>,
        #[arg(
            long,
            value_name = "N",
            requires = "around_entry",
            help = "Number of entries on either side of the anchor (default: 2)"
        )]
        entry_context: Option<u64>,
        #[arg(long, default_value_t = 200000, value_parser = positive_usize)]
        max_chars: usize,
        #[arg(long, default_value_t = 0)]
        offset: usize,
    },
    #[command(about = "Summarize session activity over time")]
    Timeline {
        #[arg(long)]
        since: Option<String>,
        #[arg(long)]
        until: Option<String>,
        #[arg(long, default_value_t = 30, value_parser = positive_u64)]
        idle_minutes: u64,
    },
    #[command(about = "Refresh the local search index")]
    Index {
        #[arg(
            long,
            value_parser = PossibleValuesParser::new(["compact", "full"]).try_map(|v| v.parse::<Coverage>()),
            help = "Set search coverage in the config file and rebuild the search index to match"
        )]
        coverage: Option<Coverage>,
    },
    #[command(about = "Delete the sessions on the exclusion list from the search index")]
    Forget {
        #[arg(
            long,
            help = "Check whether the index still holds listed sessions without writing or scrubbing"
        )]
        check: bool,
    },
    #[command(about = "List session metadata")]
    Sessions,
    #[command(about = "Stream entries from a session")]
    Entries { session: SessionKey },
    #[command(about = "Show a session's last entries")]
    Tail {
        session: SessionKey,
        #[arg(
            short = 'n',
            long = "entries",
            value_name = "N",
            default_value_t = 10,
            value_parser = positive_usize,
            help = "Maximum number of entries to return"
        )]
        max_entries: usize,
    },
}

fn positive_usize(value: &str) -> std::result::Result<usize, String> {
    value
        .parse()
        .ok()
        .filter(|v| *v > 0)
        .ok_or_else(|| "must be a positive integer".into())
}
fn positive_u64(value: &str) -> std::result::Result<u64, String> {
    value
        .parse()
        .ok()
        .filter(|v| *v > 0)
        .ok_or_else(|| "must be a positive integer".into())
}

fn agent_values() -> PossibleValuesParser {
    PossibleValuesParser::new(
        ["all", "current"]
            .into_iter()
            .chain(Agent::ALL.map(Agent::as_str)),
    )
}

fn agent_names() -> String {
    Agent::ALL.map(Agent::as_str).join(", ")
}

fn replaced_agent_flag(error: &clap::Error) -> Option<String> {
    if error.kind() != ErrorKind::UnknownArgument {
        return None;
    }
    let ContextValue::String(arg) = error.get(ContextKind::InvalidArg)? else {
        return None;
    };
    let name = arg.strip_prefix("--")?;
    let known = matches!(name, "all" | "current") || name.parse::<Agent>().is_ok();
    let suffix = if name == "all" {
        "; to include every directory, use '--scope all'"
    } else {
        ""
    };
    known.then(|| format!("'--{name}' was replaced by '--agent {name}'{suffix}"))
}

pub(crate) fn run() -> i32 {
    let cli = Cli::try_parse().unwrap_or_else(|error| {
        replaced_agent_flag(&error)
            .map_or(error, |message| {
                Cli::command().error(ErrorKind::UnknownArgument, message)
            })
            .exit()
    });
    let env = std::env::vars().collect::<BTreeMap<_, _>>();
    let mut stdout = io::stdout().lock();
    let stderr = io::stderr().is_terminal();
    let terminal = Terminal {
        tty: io::stdin().is_terminal() && stderr,
        stderr,
        stdout: stdout.is_terminal(),
        input: &mut io::stdin().lock(),
        prompt: &mut io::stderr(),
    };
    match execute(
        &cli,
        &env,
        build_limit(&env),
        &mut stdout,
        terminal,
        &progress::Worker {
            refresh: &search_worker::schedule,
            clear: &search_worker::clear,
        },
    ) {
        Ok(code) => code,
        Err(error) if broken_pipe(&error) => 0,
        Err(error) => {
            let diagnostic = fatal(&error);
            let message = if matches!(&cli.command, Command::Search(args) if !args.patterns.file.is_empty())
            {
                Cow::Owned(search_text::DisplayText(&diagnostic.message).to_string())
            } else {
                Cow::Borrowed(diagnostic.message.as_str())
            };
            let _ = writeln!(io::stderr().lock(), "{}: {message}", diagnostic.code);
            if cli.common.format == "json" {
                let envelope: Envelope<()> = Envelope {
                    version: 1,
                    incomplete: true,
                    diagnostics: vec![diagnostic],
                    data: None,
                };
                if let Err(error) = json(&mut stdout, &envelope)
                    && broken_pipe(&error)
                {
                    return 0;
                }
            }
            2
        }
    }
}

#[expect(clippy::too_many_lines, reason = "Keep command dispatch together")]
fn execute(
    cli: &Cli,
    env: &BTreeMap<String, String>,
    build_limit: Option<u64>,
    out: &mut dyn Write,
    terminal: Terminal<'_>,
    worker: &progress::Worker<'_>,
) -> Result<i32> {
    if let Command::RefreshSearchIndex { directory } = &cli.command {
        return search_worker::run(directory).map(|()| 0);
    }
    let home = env
        .get("HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| Error::InvalidArgument("HOME is required to resolve store roots".into()))?;
    let cwd = std::env::current_dir().map_err(output_error)?;
    let time_zone = zone(cli.common.time_zone.as_deref(), env)?;
    let filter = filter(&cli.common, env, &home, &cwd)?;
    let config_path = config::locate(&home, env)?;
    let (config, exclusions) = configure(cli, &config_path)?;
    let is_json = cli.common.format == "json";
    let indexing = matches!(cli.command, Command::Index { .. });
    let interactive = !indexing && !is_json && !env.contains_key("CI") && terminal.tty;
    if matches!(cli.command, Command::Forget { .. }) {
        if exclusions.is_none() {
            return Err(Error::InvalidArgument(
                "forget needs an exclusion list from --exclude-file or exclude_file in the config file"
                    .into(),
            ));
        }
        if !cli.common.session.is_empty() {
            return Err(Error::InvalidArgument(
                "forget takes its sessions from the exclusion list, not from --session".into(),
            ));
        }
    }
    let ctx = context(&cli.common, env, &home, &cwd, time_zone, &config)?
        .with_exclusions(exclusions.unwrap_or_default());
    let stderr = progress::Stderr::new(
        match (terminal.stderr, indexing) {
            (true, true) => progress::Notices::All,
            (true, false) => progress::Notices::Clearing,
            (false, _) => progress::Notices::None,
        },
        if indexing {
            terminal.stderr
        } else {
            interactive && (!matches!(cli.command, Command::Search(_)) || terminal.stdout)
        },
        matches!(&cli.command, Command::Search(args) if !args.snippets.no_preview_snippet),
        worker,
    );
    let refreshing = refresh_options(indexing, interactive, build_limit, &stderr);
    let mut gate = Gate {
        config,
        path: config_path,
        terminal,
    };
    match &cli.command {
        Command::Search(args) => {
            let format = if is_json {
                SearchFormat::Json
            } else {
                SearchFormat::Text {
                    highlight: args.color.highlights(gate.terminal.stdout, env),
                }
            };
            run_search(
                &ctx,
                refreshing,
                filter,
                args,
                format,
                gate.terminal.input,
                out,
            )
        }
        Command::Read {
            session,
            mode,
            around_entry,
            entry_context,
            max_chars,
            offset,
        } => {
            validate_key(session, &filter.agents)?;
            let window = around_entry.map(|index| EntryWindow {
                index,
                context: entry_context.unwrap_or(2),
            });
            let mode = mode
                .as_deref()
                .unwrap_or_else(|| if window.is_some() { "log" } else { "lite" });
            let options = ReadOptions {
                mode: match mode {
                    "full" => ReadMode::Full,
                    "log" => ReadMode::Log,
                    _ => ReadMode::Lite,
                },
                max_chars: *max_chars,
                offset: *offset,
                window,
            };
            let result = read_data(
                read(&ctx, session, &options, &refreshing)?,
                window.is_some(),
            )?;
            if is_json {
                emit(out, &result, true)
            } else {
                diagnostics(&result.diagnostics);
                if let Some(data) = result.data {
                    let written = if window.is_some() {
                        write!(out, "{}", search_text::DisplayLines(&data.body))
                    } else {
                        write!(out, "{}", data.body)
                    };
                    written.map_err(output_error)?;
                    if let Some(next_offset) = data.next_offset {
                        if let Some(EntryWindow { index, context }) = window {
                            eprintln!(
                                "Transcript truncated; continue with --offset {next_offset} --around-entry {index} --entry-context {context} --mode {mode}"
                            );
                        } else {
                            eprintln!("Transcript truncated; continue with --offset {next_offset}");
                        }
                    }
                }
                Ok(i32::from(result.incomplete))
            }
        }
        Command::Timeline {
            since,
            until,
            idle_minutes,
        } => {
            let (since, until) = window(
                since.as_deref(),
                until.as_deref(),
                filter.days,
                ctx.now_ms,
                &TimeZone::get(&ctx.time_zone)?,
            )?;
            let idle_ms = idle_minutes
                .checked_mul(60_000)
                .ok_or_else(|| Error::InvalidArgument("idle-minutes is too large".into()))?;
            let options = TimelineOptions {
                filter,
                since,
                until,
                idle_ms,
            };
            let result = gated(&ctx, refreshing, &mut gate, |ctx, refreshing| {
                convert(timeline(ctx, &options, refreshing)?, |v| {
                    TimelineDataDto::try_from(v)
                })
            })?;
            emit(out, &result, is_json)
        }
        Command::RefreshSearchIndex { .. } => unreachable!(),
        Command::Index { .. } => emit(out, &refresh(&ctx, &filter.agents, &refreshing)?, is_json),
        Command::Forget { check } => {
            if *check {
                emit(out, &forget_check(&ctx, FORGET_CHECK_WAIT)?, is_json)
            } else {
                let options = ForgetOptions {
                    wait: FORGET_WAIT,
                    observer: Some(&stderr),
                };
                emit(out, &forget(&ctx, &options)?, is_json)
            }
        }
        Command::Sessions => {
            let result = gated(&ctx, refreshing, &mut gate, |ctx, refreshing| {
                convert(sessions(ctx, &filter, refreshing)?, |s| {
                    SessionsDataDto::try_from(s.as_slice())
                })
            })?;
            emit(out, &result, is_json)
        }
        Command::Entries { session } => {
            validate_key(session, &filter.agents)?;
            write_entries(out, is_json, |emit| {
                entries(&ctx, session, &refreshing, emit)
            })
        }
        Command::Tail {
            session,
            max_entries,
        } => {
            validate_key(session, &filter.agents)?;
            let options = TailOptions {
                max_entries: *max_entries,
                kinds: filter.kinds,
            };
            write_entries(out, is_json, |emit| {
                let Envelope {
                    version,
                    incomplete,
                    diagnostics,
                    data,
                } = tail_with(&ctx, session, &options, Some(&stderr))?;
                let session = data
                    .map(|TailResult { session, entries }| {
                        entries
                            .into_iter()
                            .try_for_each(&mut *emit)
                            .map(|()| session)
                    })
                    .transpose()?;
                Ok(Envelope {
                    version,
                    incomplete,
                    diagnostics,
                    data: session,
                })
            })
        }
    }
}

#[cfg(feature = "test-hooks")]
fn build_limit(env: &BTreeMap<String, String>) -> Option<u64> {
    env.get("SLIMETRAIL_TEST_BUILD_LIMIT_MS")?.parse().ok()
}

#[cfg(not(feature = "test-hooks"))]
const fn build_limit(_: &BTreeMap<String, String>) -> Option<u64> {
    None
}

fn configure(cli: &Cli, path: &Path) -> Result<(config::Config, Option<Exclusions>)> {
    let coverage = match &cli.command {
        Command::Index { coverage } => *coverage,
        _ => None,
    };
    let stored = if coverage.is_some() {
        config::load_for_rewrite(path)
    } else {
        config::load(path)
    }?;
    let exclusions = [&cli.common.exclude_file, &stored.exclude_file]
        .into_iter()
        .flatten()
        .map(|list| slimetrail::exclude::load(list))
        .reduce(|all, list| Ok(all?.union(list?)))
        .transpose()?;
    let Some(coverage) = coverage else {
        return Ok((stored, exclusions));
    };
    config::write_coverage(path, coverage)?;
    let config = config::Config {
        coverage,
        explicit: true,
        ..stored
    };
    Ok((config, exclusions))
}

fn context(
    common: &Common,
    env: &BTreeMap<String, String>,
    home: &Path,
    cwd: &Path,
    time_zone: String,
    config: &config::Config,
) -> Result<Context> {
    let index_dir = common.index_dir.clone().unwrap_or_else(|| {
        env.get("XDG_DATA_HOME")
            .filter(|s| !s.is_empty())
            .map_or_else(|| home.join(".local/share"), PathBuf::from)
            .join("slimetrail")
    });
    Ok(Context::new(
        resolve_roots(home, env)?,
        index_dir,
        cwd.to_path_buf(),
        Timestamp::now().as_millisecond(),
        time_zone,
    )
    .with_coverage(config.coverage, config.explicit)
    .with_stores(config.stores.clone())
    .with_scratch_dir(
        env.get("TMPDIR")
            .filter(|s| !s.is_empty())
            .map_or_else(std::env::temp_dir, PathBuf::from)
            .join(format!(
                "slimetrail-tail-{}",
                rustix::process::geteuid().as_raw()
            )),
    ))
}

fn refresh_options(
    indexing: bool,
    interactive: bool,
    build_limit: Option<u64>,
    observer: &dyn Observer,
) -> RefreshOptions<'_> {
    if indexing {
        return RefreshOptions {
            observer: Some(observer),
            ..RefreshOptions::FULL
        };
    }
    let (max_ms, admission) = if interactive {
        (INTERACTIVE_BUILD_MS, Admission::AllOrNothing)
    } else {
        (BATCH_BUILD_MS, Admission::PerAgent)
    };
    RefreshOptions {
        build: BuildPolicy::Limit {
            max_ms: build_limit.unwrap_or(max_ms),
            admission,
        },
        observer: Some(observer),
        ..RefreshOptions::QUERY
    }
}

fn rerun<'a>(
    ctx: &Context,
    refreshing: RefreshOptions<'a>,
    gate: &mut Gate<'_>,
    estimate: &JobEstimate,
) -> Result<(Context, RefreshOptions<'a>)> {
    let limit_ms = match refreshing.build {
        BuildPolicy::Limit { max_ms, .. } => Some(max_ms),
        BuildPolicy::Inline => None,
    };
    let choice = prompt::ask(
        estimate,
        &gate.config,
        limit_ms,
        gate.terminal.input,
        gate.terminal.prompt,
    )?;
    let Some(choice) = choice else {
        let build = match refreshing.build {
            BuildPolicy::Limit { max_ms, .. } => BuildPolicy::Limit {
                max_ms,
                admission: Admission::PerAgent,
            },
            BuildPolicy::Inline => BuildPolicy::Inline,
        };
        return Ok((
            ctx.clone(),
            RefreshOptions {
                build,
                ..refreshing
            },
        ));
    };
    if choice.save {
        config::write_coverage(&gate.path, choice.coverage)?;
    }
    let locked = estimate.coverage_locked;
    let ctx = ctx.clone().with_coverage(
        if locked {
            ctx.coverage
        } else {
            choice.coverage
        },
        ctx.coverage_explicit || !locked,
    );
    let refreshing = RefreshOptions {
        build: BuildPolicy::Inline,
        ..refreshing
    };
    Ok((ctx, refreshing))
}

fn gated<T>(
    ctx: &Context,
    refreshing: RefreshOptions<'_>,
    gate: &mut Gate<'_>,
    mut run: impl FnMut(&Context, &RefreshOptions<'_>) -> Result<Envelope<T>>,
) -> Result<Envelope<T>> {
    match run(ctx, &refreshing) {
        Err(Error::IndexRequired(estimate)) => {
            let (ctx, refreshing) = rerun(ctx, refreshing, gate, &estimate)?;
            run(&ctx, &refreshing)
        }
        other => other,
    }
}

fn pattern_io(path: &Path, source: io::Error) -> Error {
    Error::Io {
        path: path.into(),
        source,
    }
}

fn read_patterns(
    input: &mut dyn BufRead,
    path: &Path,
    remaining: &mut usize,
    mut add: impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    let mut buffer = Vec::new();
    let mut first = true;
    loop {
        buffer.clear();
        let read = (&mut *input)
            .take(((*remaining).min(PATTERN_LINE_BYTES) + 1) as u64)
            .read_until(b'\n', &mut buffer)
            .map_err(|source| pattern_io(path, source))?;
        if read == 0 {
            return Ok(());
        }
        *remaining = remaining.checked_sub(read).ok_or_else(|| {
            Error::InvalidArgument(format!(
                "pattern files and stdin exceed 16 MiB in total while reading {}",
                path.display()
            ))
        })?;
        if read > PATTERN_LINE_BYTES {
            return Err(Error::InvalidArgument(format!(
                "pattern line exceeds 64 KiB in {}",
                path.display()
            )));
        }
        let line = std::str::from_utf8(&buffer)
            .map_err(|error| pattern_io(path, io::Error::new(io::ErrorKind::InvalidData, error)))?;
        let line = line.strip_suffix('\n').unwrap_or(line);
        let line = line.strip_suffix('\r').unwrap_or(line);
        let pattern = if first {
            line.strip_prefix('\u{feff}').unwrap_or(line)
        } else {
            line
        };
        first = false;
        if !pattern.is_empty() {
            add(pattern)?;
        }
    }
}

fn search_queries(args: &SearchArgs, input: &mut dyn BufRead) -> Result<(String, QuerySet)> {
    let mut seen_negative = BTreeSet::new();
    let not_patterns: Vec<_> = args
        .patterns
        .not
        .iter()
        .filter(|value| seen_negative.insert(value.as_str()))
        .cloned()
        .collect();
    QuerySet::validate_count(not_patterns.len() + 1)?;
    let mut positive = Vec::new();
    let mut seen = BTreeSet::new();
    let mut add = |value: &str| {
        if !seen.contains(value) {
            QuerySet::validate_count(positive.len() + 1 + not_patterns.len())?;
            seen.insert(value.to_owned());
            positive.push(value.to_owned());
        }
        Ok(())
    };
    args.query
        .iter()
        .chain(&args.patterns.regexp)
        .try_for_each(|value| add(value))?;
    let stdin = OsStr::new("-");
    if args
        .patterns
        .file
        .iter()
        .filter(|path| path.as_os_str() == stdin)
        .count()
        > 1
    {
        return Err(Error::InvalidArgument(
            "-f - may only be specified once".into(),
        ));
    }
    let mut remaining = PATTERN_FILE_BYTES;
    for path in &args.patterns.file {
        if path.as_os_str() == stdin {
            read_patterns(input, path, &mut remaining, &mut add)?;
        } else {
            let file = File::open(path).map_err(|source| pattern_io(path, source))?;
            read_patterns(&mut BufReader::new(file), path, &mut remaining, &mut add)?;
        }
    }
    let mut positive = positive.into_iter();
    let query = positive
        .next()
        .ok_or_else(|| Error::InvalidArgument("no search pattern".into()))?;
    Ok((
        query,
        QuerySet {
            more_patterns: positive.collect(),
            explicit_input: !args.patterns.regexp.is_empty() || !args.patterns.file.is_empty(),
            not_patterns,
            all_match: args.patterns.all_match,
        },
    ))
}

fn run_search(
    ctx: &Context,
    refreshing: RefreshOptions<'_>,
    filter: Filter,
    args: &SearchArgs,
    format: SearchFormat,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> Result<i32> {
    if args.count && args.refs_only {
        return Err(Error::InvalidArgument(
            "--count cannot be combined with --refs-only".into(),
        ));
    }
    if args.refs_only && matches!(format, SearchFormat::Json) {
        return Err(Error::InvalidArgument(
            "--refs-only applies to text output; JSON results already include ref".into(),
        ));
    }
    let entry_filter = args.entry_filter.resolve(&ctx.time_zone)?;
    if !args.patterns.file.is_empty() {
        validate_search_limits((!args.count).then_some(args.max_results), &entry_filter)?;
    }
    let (query, patterns) = search_queries(args, input)?;
    let options = SearchOptions {
        filter,
        entry_filter,
        with_locations: args.snippets.with_locations,
        query,
        patterns,
        mode: if args.count {
            SearchMode::Count
        } else {
            SearchMode::Ranked
        },
        regex: args.syntax.regex,
        case_mode: args.case.mode(),
        whole_word: args.word_regexp,
        sort: args.sort.unwrap_or(match format {
            SearchFormat::Json => Sort::Score,
            SearchFormat::Text { .. } => Sort::Recent,
        }),
        max_results: args.max_results,
        max_snippets: if args.refs_only {
            0
        } else {
            args.snippets.max_snippets
        },
        context_chars: args.snippets.context,
    };
    let highlight = match format {
        SearchFormat::Json => {
            let result = convert(search(ctx, &options, &refreshing)?, |v| {
                SearchDataDto::try_from(v)
            })?;
            return emit(out, &result, true);
        }
        SearchFormat::Text { highlight } => highlight,
    };
    if args.count {
        let result = search(ctx, &options, &refreshing)?;
        diagnostics(&result.diagnostics);
        let total = result
            .data
            .and_then(|data| data.total)
            .ok_or_else(|| Error::InvalidArgument("count search returned no totals".into()))?;
        search_text::totals(out, &total, result.incomplete).map_err(output_error)?;
        return Ok(i32::from(result.incomplete));
    }
    let mut first = true;
    let mut closed = false;
    let result = search_for_display(ctx, &options, &refreshing, highlight, &mut |hit| {
        let layout = if args.refs_only {
            Layout::Refs
        } else {
            Layout::Block {
                first,
                sort: options.sort,
            }
        };
        let flow = stream_hit(out, &SearchHitDtoWithSnippets::try_from(hit)?, layout)?;
        first = false;
        closed |= flow.is_break();
        Ok(flow)
    })?;
    diagnostics(&result.diagnostics);
    if closed {
        return Ok(0);
    }
    if !args.refs_only {
        let count = result.data.as_ref().map_or(0, |data| data.count);
        search_text::footer(out, count, result.incomplete).map_err(output_error)?;
    }
    Ok(i32::from(result.incomplete))
}

#[derive(Clone, Copy)]
enum Layout {
    Refs,
    Block { first: bool, sort: Sort },
}

fn stream_hit(
    out: &mut dyn Write,
    hit: &search_text::Hit,
    layout: Layout,
) -> Result<ControlFlow<()>> {
    let written = match layout {
        Layout::Refs => search_text::reference(out, hit),
        Layout::Block { first, sort } => search_text::hit(out, hit, first, sort),
    };
    match written.map_err(output_error) {
        Ok(()) => Ok(ControlFlow::Continue(())),
        Err(error) if broken_pipe(&error) => Ok(ControlFlow::Break(())),
        Err(error) => Err(error),
    }
}

fn zone(explicit: Option<&str>, env: &BTreeMap<String, String>) -> Result<String> {
    let name = explicit
        .or_else(|| env.get("TZ").map(String::as_str))
        .filter(|s| !s.is_empty());
    let zone = match name {
        Some(name) => TimeZone::get(name).map_err(|_| {
            Error::InvalidArgument("invalid IANA time zone; use --time-zone Area/Location".into())
        })?,
        None => TimeZone::try_system().map_err(|_| {
            Error::InvalidArgument("cannot determine system time zone; use --time-zone".into())
        })?,
    };
    zone.iana_name().map(String::from).ok_or_else(|| {
        Error::InvalidArgument("system time zone has no IANA name; use --time-zone".into())
    })
}

fn filter(
    common: &Common,
    env: &BTreeMap<String, String>,
    home: &Path,
    cwd: &Path,
) -> Result<Filter> {
    let agents = common
        .agent
        .iter()
        .map(|name| agent_selection(name, env))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect();
    for key in &common.session {
        validate_key(key, &agents)?;
    }
    let agents = if agents.is_empty() {
        common.session.iter().map(|key| key.agent).collect()
    } else {
        agents
    };
    let target = common.cwd.as_deref().unwrap_or(cwd);
    let target = if target == Path::new("~") {
        home.to_path_buf()
    } else if let Ok(rest) = target.strip_prefix("~/") {
        home.join(rest)
    } else {
        target.to_path_buf()
    };
    Ok(Filter {
        agents,
        cwd: target,
        scope: match common.scope.as_str() {
            "current" => Scope::Current,
            "subtree" => Scope::Subtree,
            "all" => Scope::All,
            _ => Scope::Siblings,
        },
        app: common.app.clone(),
        days: common.days,
        kinds: common
            .kind
            .iter()
            .filter_map(|kind| match kind.as_str() {
                "message" => Some(Kind::Message),
                "tool" => Some(Kind::Tool),
                "meta" => Some(Kind::Meta),
                _ => None,
            })
            .collect(),
        archived: common.archived,
        branch: common.branch.clone().filter(|branch| !branch.is_empty()),
        sessions: common.session.iter().cloned().collect(),
    })
}

fn agent_selection(name: &str, env: &BTreeMap<String, String>) -> Result<Vec<Agent>> {
    match name {
        "all" => Ok(Agent::ALL.to_vec()),
        "current" => env
            .get("AGENT_HARNESS")
            .ok_or_else(|| Error::InvalidArgument("--agent current requires AGENT_HARNESS".into()))?
            .to_lowercase()
            .parse()
            .map(|agent| vec![agent])
            .map_err(|_| {
                Error::InvalidArgument(format!("AGENT_HARNESS must name one of {}", agent_names()))
            }),
        agent => Ok(vec![agent.parse()?]),
    }
}

fn validate_key(key: &SessionKey, agents: &BTreeSet<Agent>) -> Result<()> {
    if !agents.is_empty() && !agents.contains(&key.agent) {
        return Err(Error::InvalidArgument(
            "session reference conflicts with agent selection".into(),
        ));
    }
    Ok(())
}

fn boundary(value: &str, until: bool, zone: &TimeZone) -> Result<i64> {
    if let Ok(timestamp) = value.parse::<Timestamp>() {
        return Ok(timestamp.as_millisecond());
    }
    let dt = if value.len() == 10 {
        let date = value
            .parse::<civil::Date>()
            .map_err(|_| Error::InvalidArgument("expected ISO date or datetime".into()))?;
        let date = if until { date.tomorrow()? } else { date };
        date.at(0, 0, 0, 0)
    } else {
        value
            .parse::<civil::DateTime>()
            .map_err(|_| Error::InvalidArgument("expected ISO date or datetime".into()))?
    };
    local_boundary(dt, zone)
}

fn local_boundary(dt: civil::DateTime, zone: &TimeZone) -> Result<i64> {
    zone.to_ambiguous_zoned_datetime(dt)
        .unambiguous()
        .map(|z| z.timestamp().as_millisecond())
        .map_err(|_| {
            Error::InvalidArgument(
                "ambiguous or nonexistent local datetime; supply an explicit UTC offset".into(),
            )
        })
}

fn search_boundary(value: &str, until: bool, zone: &TimeZone) -> Result<i64> {
    let parts = DateTimeParser::new()
        .parse_pieces(value)
        .map_err(|_| Error::InvalidArgument("expected ISO date or datetime".into()))?;
    if parts.offset().is_some() {
        return Ok(value.parse::<Timestamp>()?.as_millisecond());
    }
    let dt = match parts.time() {
        Some(time) => parts.date().to_datetime(time),
        None if until => parts.date().tomorrow()?.at(0, 0, 0, 0),
        None => parts.date().at(0, 0, 0, 0),
    };
    let resolved = zone.to_ambiguous_zoned_datetime(dt);
    if resolved.is_ambiguous() {
        return Err(Error::InvalidArgument(
            "ambiguous or nonexistent local datetime; supply an explicit UTC offset".into(),
        ));
    }
    Ok(resolved.unambiguous()?.timestamp().as_millisecond())
}

fn window(
    since: Option<&str>,
    until: Option<&str>,
    days: Option<u32>,
    now: i64,
    zone: &TimeZone,
) -> Result<(i64, i64)> {
    if since.is_some() && days.is_some() {
        return Err(Error::InvalidArgument(
            "use either --since or --days".into(),
        ));
    }
    let until = until
        .map(|v| boundary(v, true, zone))
        .transpose()?
        .unwrap_or(now);
    let since = match (since, days) {
        (Some(value), _) => boundary(value, false, zone)?,
        (_, Some(days)) if days > 0 => until
            .checked_sub(i64::from(days) * 86_400_000)
            .ok_or_else(|| Error::InvalidArgument("days is too large".into()))?,
        _ => {
            return Err(Error::InvalidArgument(
                "timeline requires --since or positive --days".into(),
            ));
        }
    };
    if since >= until {
        return Err(Error::InvalidArgument("since must precede until".into()));
    }
    Ok((since, until))
}

fn read_data(mut value: Envelope<ReadPage>, windowed: bool) -> Result<Envelope<ReadDataDto>> {
    if windowed
        && value.incomplete
        && let Some(page) = &mut value.data
    {
        let session = &mut page.session;
        let valid = |ts: &i64| Timestamp::from_millisecond(*ts).is_ok();
        let timestamps = (
            session.started_at.filter(valid),
            session.updated_at.filter(valid),
        );
        if timestamps != (session.started_at, session.updated_at) {
            (session.started_at, session.updated_at) = timestamps;
            value.diagnostics.push(Diagnostic {
                agent: Some(session.key.agent),
                source: Some(session.source.clone()),
                code: "read_metadata_invalid".into(),
                message: "Could not render session metadata in window: invalid timestamp".into(),
            });
        }
    }
    convert(value, |page| ReadDataDto::try_from(page))
}

fn convert<T, U>(
    value: Envelope<T>,
    transform: impl FnOnce(&T) -> Result<U>,
) -> Result<Envelope<U>> {
    Ok(Envelope {
        version: 1,
        incomplete: value.incomplete,
        diagnostics: value.diagnostics,
        data: value.data.as_ref().map(transform).transpose()?,
    })
}
fn emit<T: Serialize>(out: &mut dyn Write, value: &Envelope<T>, is_json: bool) -> Result<i32> {
    diagnostics(&value.diagnostics);
    if is_json {
        json(out, value)?;
    } else if let Some(data) = &value.data {
        serde_json::to_writer_pretty(&mut *out, data)?;
        writeln!(out).map_err(output_error)?;
    }
    Ok(i32::from(value.incomplete))
}
fn json(out: &mut dyn Write, value: &impl Serialize) -> Result<()> {
    serde_json::to_writer(&mut *out, value)?;
    writeln!(out).map_err(output_error)
}
fn diagnostics(values: &[Diagnostic]) {
    let mut stderr = io::stderr().lock();
    for diagnostic in values {
        let identity = diagnostic
            .agent
            .map(|agent| agent.to_string())
            .into_iter()
            .chain(diagnostic.source.iter().cloned())
            .collect::<Vec<_>>()
            .join(" ");
        let _ = writeln!(
            stderr,
            "{}: {}{}",
            diagnostic.code,
            if identity.is_empty() {
                String::new()
            } else {
                format!("[{identity}] ")
            },
            diagnostic.message
        );
    }
}
fn fatal(error: &Error) -> Diagnostic {
    Diagnostic {
        agent: None,
        source: None,
        code: "fatal".into(),
        message: error.to_string(),
    }
}
fn output_error(source: io::Error) -> Error {
    Error::Io {
        path: "<output>".into(),
        source,
    }
}
fn broken_pipe(error: &Error) -> bool {
    match error {
        Error::Io { source, .. } => source.kind() == io::ErrorKind::BrokenPipe,
        Error::Json(e) => e.io_error_kind() == Some(io::ErrorKind::BrokenPipe),
        _ => false,
    }
}

fn write_entries(
    out: &mut dyn Write,
    is_json: bool,
    read: impl FnOnce(&mut dyn FnMut(Entry) -> Result<()>) -> Result<Envelope<Session>>,
) -> Result<i32> {
    let mut started = false;
    let result = read(&mut |entry| {
        let dto = EntryDto::try_from(&entry)?;
        if is_json {
            if started {
                write!(out, ",").map_err(output_error)?;
            } else {
                write!(out, "{{\"version\":1,\"data\":{{\"entries\":[").map_err(output_error)?;
                started = true;
            }
            serde_json::to_writer(&mut *out, &dto)?;
        } else {
            writeln!(out, "{}", dto.text).map_err(output_error)?;
            started = true;
        }
        Ok(())
    });
    if let Err(error) = &result
        && (broken_pipe(error) || !started)
    {
        return result.map(|_| 0);
    }
    let result = result.and_then(|value| convert(value, |s| SessionDto::try_from(s)));
    let (session, incomplete, diagnostics, code) = match result {
        Ok(value) => (
            value.data,
            value.incomplete,
            value.diagnostics,
            i32::from(value.incomplete),
        ),
        Err(error) => (None, true, vec![fatal(&error)], 2),
    };
    self::diagnostics(&diagnostics);
    if is_json {
        if !started {
            write!(out, "{{\"version\":1,\"data\":{{\"entries\":[").map_err(output_error)?;
        }
        write!(out, "],\"session\":").map_err(output_error)?;
        serde_json::to_writer(&mut *out, &session)?;
        write!(out, "}},\"incomplete\":{incomplete},\"diagnostics\":").map_err(output_error)?;
        serde_json::to_writer(&mut *out, &diagnostics)?;
        writeln!(out, "}}").map_err(output_error)?;
    }
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use slimetrail::index;
    use std::{cell::RefCell, fs};

    struct Failing(io::ErrorKind, usize);

    impl Write for Failing {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let count = self.1.min(bytes.len());
            if count == 0 {
                return Err(self.0.into());
            }
            self.1 -= count;
            Ok(count)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn sample_hit() -> search_text::Hit {
        search_text::Hit {
            session: SessionDto {
                agent: Agent::Codex,
                id: "one".into(),
                r#ref: "codex:one".into(),
                source: String::new(),
                title: None,
                cwd: None,
                branch: None,
                first_ts: None,
                last_ts: None,
                parent_ref: None,
                archived: false,
            },
            score: 3,
            matches: 1,
            by_kind: BTreeMap::new(),
            snippets: Vec::new(),
            snippet_locations: None,
            first_match_ts: None,
        }
    }

    #[test]
    fn stream_hit_writes_the_hit_and_continues() {
        let mut written = Vec::new();
        assert_eq!(
            stream_hit(&mut written, &sample_hit(), Layout::Refs).unwrap(),
            ControlFlow::Continue(())
        );
        assert_eq!(written, b"codex:one\n");
    }

    #[test]
    fn stream_hit_stops_when_the_reader_closed_the_pipe() {
        let mut closed = Failing(io::ErrorKind::BrokenPipe, 0);
        assert_eq!(
            stream_hit(&mut closed, &sample_hit(), Layout::Refs).unwrap(),
            ControlFlow::Break(())
        );
    }

    #[test]
    fn stream_hit_reports_other_write_failures() {
        let mut full = Failing(io::ErrorKind::StorageFull, 0);
        let Err(Error::Io { source, .. }) = stream_hit(&mut full, &sample_hit(), Layout::Refs)
        else {
            panic!("a write failure other than a closed pipe must be an error");
        };
        assert_eq!(source.kind(), io::ErrorKind::StorageFull);
    }

    struct Run {
        code: i32,
        stdout: String,
        prompt: String,
        launches: Vec<(PathBuf, BTreeSet<Agent>)>,
    }

    fn codex(root: &Path, text: &str) {
        codex_session(root, "sample", text);
    }

    fn codex_session(root: &Path, id: &str, text: &str) {
        let records = [
            serde_json::json!({"type":"session_meta","payload":{"id":id,"cwd":"/fixture/app"}}),
            serde_json::json!({"type":"response_item","timestamp":"2026-10-25T00:30:00Z","payload":{"type":"message","role":"user","content":text}}),
            serde_json::json!({"type":"response_item","timestamp":"2026-10-25T00:40:00Z","payload":{"type":"message","role":"assistant","content":"Second reply"}}),
        ];
        let path = root.join("codex/sessions").join(format!("{id}.jsonl"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            path,
            records
                .iter()
                .map(|r| r.to_string() + "\n")
                .collect::<String>(),
        )
        .unwrap();
    }

    fn invoke(root: &Path, args: &[&str], limit: u64, answer: &str) -> Run {
        invoke_with_terminal(root, args, limit, answer, false, &[])
    }

    fn invoke_with_terminal(
        root: &Path,
        args: &[&str],
        limit: u64,
        answer: &str,
        stdout_is_terminal: bool,
        overrides: &[(&str, &str)],
    ) -> Run {
        let index_dir = root.join("index");
        let cli = Cli::try_parse_from(
            ["slimetrail", "--index-dir", index_dir.to_str().unwrap()]
                .into_iter()
                .chain(["--scope", "all"])
                .chain(args.iter().copied()),
        )
        .unwrap();
        let path = |name: &str| root.join(name).to_string_lossy().into_owned();
        let mut env = BTreeMap::from([
            ("HOME".into(), path("")),
            ("CODEX_HOME".into(), path("codex")),
            ("XDG_DATA_HOME".into(), path("data")),
            ("XDG_CONFIG_HOME".into(), path("config")),
            ("TZ".into(), "UTC".into()),
        ]);
        env.extend(
            overrides
                .iter()
                .map(|&(name, value)| (name.into(), value.into())),
        );
        let (mut stdout, mut prompt) = (Vec::new(), Vec::new());
        let launches = RefCell::new(Vec::new());
        let code = execute(
            &cli,
            &env,
            Some(limit),
            &mut stdout,
            Terminal {
                tty: true,
                stderr: false,
                stdout: stdout_is_terminal,
                input: &mut answer.as_bytes(),
                prompt: &mut prompt,
            },
            &progress::Worker {
                clear: &|_| false,
                refresh: &|ctx, agents| {
                    launches
                        .borrow_mut()
                        .push((ctx.index_dir.clone(), agents.clone()));
                },
            },
        )
        .unwrap();
        Run {
            code,
            stdout: String::from_utf8(stdout).unwrap(),
            prompt: String::from_utf8(prompt).unwrap(),
            launches: launches.into_inner(),
        }
    }

    fn settings<T: rusqlite::types::FromSql>(root: &Path, column: &str) -> T {
        rusqlite::Connection::open(root.join("index").join(index::DATABASE))
            .unwrap()
            .query_row(&format!("SELECT {column} FROM settings"), [], |r| r.get(0))
            .unwrap()
    }

    fn stored_coverage(root: &Path) -> String {
        settings(root, "coverage")
    }

    fn published_then_changed(root: &Path) {
        codex(root, "Published needle");
        assert_eq!(invoke(root, &["--agent=codex", "index"], 0, "").code, 0);
        codex(root, "Changed needle that is not indexed yet");
    }

    const SEARCH: [&str; 3] = ["--agent=codex", "search", "needle"];

    #[test]
    fn search_reads_pattern_lines_from_the_terminal_input() {
        let dir = tempfile::tempdir().unwrap();
        codex(dir.path(), "needle beside berry");
        let run = invoke(
            dir.path(),
            &["--agent=codex", "search", "-f", "-", "--format=json"],
            u64::MAX,
            "needle\nberry\n",
        );
        assert_eq!(run.code, 0);
        let output: serde_json::Value = serde_json::from_str(&run.stdout).unwrap();
        assert_eq!(
            output["data"]["patterns"],
            serde_json::json!(["needle", "berry"])
        );
        assert_eq!(output["data"]["results"][0]["matches"], 2);
    }

    #[test]
    fn pattern_input_budget_counts_all_bytes_across_sources() {
        let mut remaining = 9;
        let mut terms = Vec::new();
        let mut add = |value: &str| {
            terms.push(value.to_owned());
            Ok(())
        };
        read_patterns(
            &mut &b"one\n\n"[..],
            Path::new("one"),
            &mut remaining,
            &mut add,
        )
        .unwrap();
        let mut too_long: &[u8] = b"too long without newline";
        let error = read_patterns(&mut too_long, Path::new("-"), &mut remaining, add).unwrap_err();
        assert!(error.to_string().contains("exceed 16 MiB in total"));
        assert_eq!(terms, ["one"]);
        assert_eq!(too_long, b"ong without newline");
        let line = vec![b' '; PATTERN_LINE_BYTES + 2];
        let mut input = line.as_slice();
        let mut remaining = PATTERN_FILE_BYTES;
        let error = read_patterns(&mut input, Path::new("long"), &mut remaining, |_| {
            panic!("a partial line must never be treated as a pattern")
        })
        .unwrap_err();
        assert!(error.to_string().contains("pattern line exceeds 64 KiB"));
        assert_eq!(input, b" ");
    }

    #[test]
    fn cold_terminal_search_preview_respects_locations_opt_out_and_json() {
        const CHILD_MODE: &str = "SLIMETRAIL_TEST_PREVIEW_MODE";
        if let Ok(mode) = std::env::var(CHILD_MODE) {
            let dir = tempfile::tempdir().unwrap();
            codex(dir.path(), "private synthetic needle\u{1b}");
            let mut args = vec!["--agent=codex", "search", "needle", "--with-locations"];
            match mode.as_str() {
                "no-snippet" => args.push("--no-preview-snippet"),
                "json" => args.push("--format=json"),
                "excluded" => {
                    args.extend(["--not", "private"]);
                    codex_session(dir.path(), "kept", "eligible synthetic needle");
                    for (id, seconds) in [("sample", 2), ("kept", 1)] {
                        fs::File::open(dir.path().join(format!("codex/sessions/{id}.jsonl")))
                            .unwrap()
                            .set_modified(
                                std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds),
                            )
                            .unwrap();
                    }
                }
                "count" => args.push("--count"),
                "located" => {}
                _ => panic!("unknown preview test mode"),
            }
            let run = invoke_with_terminal(dir.path(), &args, u64::MAX, "", true, &[]);
            assert_eq!(run.code, 0);
            assert!(!run.stdout.contains("Found "));
            if mode == "count" {
                assert_eq!(run.stdout, "Matching sessions: 1\nMatches: 1\n");
            }
            return;
        }
        // A subprocess captures the real stderr renderer while the rig simulates a TTY.
        for mode in ["located", "no-snippet", "json", "excluded", "count"] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cli::tests::cold_terminal_search_preview_respects_locations_opt_out_and_json",
                    "--nocapture",
                ])
                .env(CHILD_MODE, mode)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
            let stderr = String::from_utf8(output.stderr).unwrap();
            let stderr = stderr
                .lines()
                .filter(|line| !line.starts_with("search_coverage:"))
                .fold(String::new(), |mut output, line| {
                    output.push_str(line);
                    output.push('\n');
                    output
                });
            let label = "Found codex:sample while searching history…";
            match mode {
                "located" => assert_eq!(
                    stderr,
                    format!(
                        "{label}\n  [entry 0] [user/message] private synthetic needle\\u{{1b}}\n"
                    )
                ),
                "no-snippet" => assert_eq!(stderr, format!("{label}\n")),
                "excluded" => assert_eq!(
                    stderr,
                    "Found codex:kept while searching history…\n  [entry 0] [user/message] eligible synthetic needle\n"
                ),
                _ => assert!(stderr.is_empty(), "{stderr}"),
            }
        }
    }

    #[test]
    fn terminal_search_highlights_ranked_snippets_and_respects_opt_outs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        codex_session(root, "a-first-in-index", "Prefix café needle\u{1b}");
        codex_session(
            root,
            "z-first-by-score",
            "🐌 CAFÉ\n\tNEEDLE\u{1b} / café  needle\u{1b} \u{202e}",
        );
        let title =
            serde_json::json!({"id":"z-first-by-score","thread_name":"Native café  needle\u{1b}"});
        fs::write(root.join("codex/session_index.jsonl"), format!("{title}\n")).unwrap();
        let args = ["--agent=codex", "search", "-E", r"\bcafé\s+needle\x1b"];
        let run = invoke_with_terminal(root, &args, u64::MAX, "", true, &[]);
        assert_eq!(run.code, 0);
        assert_eq!(
            run.stdout
                .lines()
                .filter(|line| line.starts_with("Ref: ") || line.starts_with("  ["))
                .collect::<Vec<_>>(),
            [
                "Ref: codex:z-first-by-score",
                "  [title] Native \x1b[1;4mcafé needle\\u{1b}\x1b[0m",
                "  [user/message] 🐌 \x1b[1;4mCAFÉ NEEDLE\\u{1b}\x1b[0m / café needle\\u{1b} \\u{202e}",
                "  [user/message] 🐌 CAFÉ NEEDLE\\u{1b} / \x1b[1;4mcafé needle\\u{1b}\x1b[0m \\u{202e}",
                "Ref: codex:a-first-in-index",
                "  [user/message] Prefix \x1b[1;4mcafé needle\\u{1b}\x1b[0m",
            ]
        );
        let expected_plain = run.stdout.replace("\x1b[1;4m", "").replace("\x1b[0m", "");
        for (stdout_is_terminal, overrides) in [
            (false, &[][..]),
            (true, &[("NO_COLOR", "1")][..]),
            (true, &[("TERM", "dumb")][..]),
        ] {
            let plain =
                invoke_with_terminal(root, &args, u64::MAX, "", stdout_is_terminal, overrides);
            assert_eq!(
                (plain.code, plain.stdout.as_str()),
                (0, expected_plain.as_str())
            );
        }
        let always = [&args[..], &["--color", "always"]].concat();
        for (stdout_is_terminal, overrides) in [
            (false, &[][..]),
            (true, &[("NO_COLOR", "1")][..]),
            (true, &[("TERM", "dumb")][..]),
        ] {
            let forced =
                invoke_with_terminal(root, &always, u64::MAX, "", stdout_is_terminal, overrides);
            assert_eq!(
                (forced.code, forced.stdout.as_str()),
                (0, run.stdout.as_str())
            );
        }
        let never = [&args[..], &["--color", "never"]].concat();
        let plain = invoke_with_terminal(root, &never, u64::MAX, "", true, &[]);
        assert_eq!((plain.code, plain.stdout), (0, expected_plain));
        for output in ["--format=json", "-l"] {
            let plain_args = [&args[..], &[output]].concat();
            let force_args = [&always[..], &[output]].concat();
            let plain = invoke_with_terminal(root, &plain_args, u64::MAX, "", true, &[]);
            let forced = invoke_with_terminal(root, &force_args, u64::MAX, "", true, &[]);
            if output == "--format=json" {
                let data: serde_json::Value = serde_json::from_str(&forced.stdout).unwrap();
                assert_eq!(
                    data["data"]["results"][0]["snippets"][0],
                    "[title] Native café needle\u{1b}"
                );
            }
            assert_eq!((forced.code, forced.stdout), (0, plain.stdout));
        }
    }

    #[test]
    fn located_snippet_prefix_preserves_highlighting_and_write_error_handling() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        codex(root, "🐌 needle\u{1b}");
        let env = BTreeMap::from([(
            "CODEX_HOME".into(),
            root.join("codex").to_string_lossy().into_owned(),
        )]);
        let ctx = Context::new(
            resolve_roots(root, &env).unwrap(),
            root.join("index"),
            root.into(),
            0,
            "UTC".into(),
        );
        let cli =
            Cli::try_parse_from(["slimetrail", "search", "needle", "--with-locations"]).unwrap();
        let Command::Search(args) = cli.command else {
            panic!("expected search")
        };
        let filter = Filter {
            agents: BTreeSet::from([Agent::Codex]),
            scope: Scope::All,
            ..Filter::default()
        };
        let run = |out: &mut dyn Write| {
            run_search(
                &ctx,
                RefreshOptions::QUERY,
                filter.clone(),
                &args,
                SearchFormat::Text { highlight: true },
                &mut io::empty(),
                out,
            )
        };
        let mut written = Vec::new();
        assert_eq!(run(&mut written).unwrap(), 0);
        let written = String::from_utf8(written).unwrap();
        let prefix = written.find("[entry 0]").unwrap();
        assert!(
            written[prefix..]
                .starts_with("[entry 0] [user/message] 🐌 \x1b[1;4mneedle\x1b[0m\\u{1b}\n")
        );
        assert_eq!(
            run(&mut Failing(io::ErrorKind::BrokenPipe, prefix)).unwrap(),
            0
        );
        let Err(Error::Io { source, .. }) = run(&mut Failing(io::ErrorKind::StorageFull, prefix))
        else {
            panic!("a hard write failure in the location prefix must be an error");
        };
        assert_eq!(source.kind(), io::ErrorKind::StorageFull);
    }

    #[cfg(feature = "test-hooks")]
    fn only_pi_fits(root: &Path, limit: u64) {
        let ctx = Context::new(
            resolve_roots(root, &BTreeMap::new()).unwrap(),
            root.join("index"),
            root.into(),
            0,
            "UTC".into(),
        );
        let estimate = index::IndexSession::open(&ctx)
            .unwrap()
            .estimate(&BTreeSet::from([Agent::Claude, Agent::Pi]))
            .unwrap();
        let millis = |agent| {
            estimate
                .agents
                .iter()
                .find(|a| a.agent == agent)
                .unwrap()
                .compact
                .millis
        };
        assert!(millis(Agent::Pi) <= limit && millis(Agent::Claude) > limit);
    }

    #[test]
    fn interactive_search_reuses_the_current_index_without_prompting() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        codex(root, "Published needle");
        assert_eq!(invoke(root, &["--agent=codex", "index"], 0, "").code, 0);
        let before: i64 = settings(root, "refresh_seq");
        let run = invoke(root, &SEARCH, 0, "y\n");
        assert_eq!(run.code, 0);
        assert_eq!(run.prompt, "");
        assert_eq!(run.launches, []);
        assert_eq!(settings::<i64>(root, "refresh_seq"), before);
        assert!(
            run.stdout.ends_with("\nReturned sessions: 1\n"),
            "{}",
            run.stdout
        );
    }

    #[test]
    fn interactive_search_reads_live_changes_while_writer_is_locked() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        published_then_changed(root);
        let lock = fs::File::options()
            .read(true)
            .write(true)
            .open(root.join("index/writer.lock"))
            .unwrap();
        lock.lock().unwrap();
        let run = invoke(root, &SEARCH, 0, "c\n");
        drop(lock);
        assert_eq!(run.code, 0);
        assert_eq!(run.prompt, "");
        assert_eq!(
            run.launches,
            [(
                fs::canonicalize(root.join("index")).unwrap(),
                BTreeSet::from([Agent::Codex]),
            )],
        );
        assert!(run.stdout.contains("Changed needle"), "{}", run.stdout);
        assert!(!root.join("config/slimetrail/config.toml").exists());
    }

    #[test]
    fn interactive_search_during_a_pending_rebuild_reads_live_changes_without_prompting() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        published_then_changed(root);
        rusqlite::Connection::open(root.join("index").join(index::DATABASE))
            .unwrap()
            .execute("UPDATE settings SET coverage_pending='full'", [])
            .unwrap();
        let run = invoke(root, &SEARCH, 0, "f\n");
        assert_eq!(run.code, 0);
        assert_eq!(run.prompt, "");
        assert!(run.stdout.contains("Changed needle"), "{}", run.stdout);
        assert!(!root.join("config/slimetrail/config.toml").exists());
        assert_eq!(settings::<String>(root, "coverage_pending"), "full");
    }

    #[test]
    fn interactive_first_build_takes_the_chosen_coverage_when_only_small_agents_fit() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let pi = root.join(".pi/agent/sessions/project/session.jsonl");
        fs::create_dir_all(pi.parent().unwrap()).unwrap();
        fs::write(&pi, include_str!("../tests/fixtures/jsonl/pi.jsonl")).unwrap();
        let claude = root.join(".claude/projects/app/large.jsonl");
        fs::create_dir_all(claude.parent().unwrap()).unwrap();
        let text = "large backlog text ".repeat(100_000);
        fs::write(
            &claude,
            serde_json::json!({"type":"user","sessionId":"large","cwd":"/fixture/app","message":{"content":text}}).to_string() + "\n",
        )
        .unwrap();
        #[cfg(feature = "test-hooks")]
        only_pi_fits(root, 20);
        let run = invoke(
            root,
            &["--agent=claude", "--agent=pi", "sessions"],
            20,
            "f\n",
        );
        assert_eq!(run.code, 0, "{}", run.prompt);
        assert!(run.prompt.contains("\n  compact "), "{}", run.prompt);
        assert!(run.prompt.contains("\n  full "), "{}", run.prompt);
        assert!(
            run.prompt
                .ends_with("Build now? [c]ompact or [y]es / [f]ull / [N]o: ")
        );
        assert_eq!(stored_coverage(root), "full");
        assert_eq!(
            fs::read_to_string(root.join("config/slimetrail/config.toml")).unwrap(),
            "coverage = \"full\"\n"
        );
        let data: serde_json::Value = serde_json::from_str(&run.stdout).unwrap();
        assert_eq!(data["count"], 2);
    }

    #[test]
    fn interactive_prompt_on_a_used_index_offers_only_its_coverage() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        published_then_changed(root);
        fs::create_dir_all(root.join("config/slimetrail")).unwrap();
        fs::write(
            root.join("config/slimetrail/config.toml"),
            "coverage = \"full\"\n",
        )
        .unwrap();
        let args = ["sessions", "--agent=codex"];
        let declined = invoke(root, &args, 0, "\n");
        assert_eq!(declined.code, 1);
        let lines: Vec<_> = declined.prompt.lines().collect();
        assert_eq!(lines.len(), 5, "{}", declined.prompt);
        assert!(lines[1].starts_with("  compact "), "{}", lines[1]);
        assert_eq!(
            lines[2],
            "The config asks for full coverage but the index is compact; run `slimetrail index` to rebuild it."
        );
        assert_eq!(
            lines[3],
            "No builds only what fits in 1 s; `slimetrail index` builds the rest."
        );
        assert_eq!(lines[4], "Build now? [y/N]: ");
        assert!(
            declined.stdout.contains("Published needle"),
            "{}",
            declined.stdout
        );
        let accepted = invoke(root, &args, 0, "y\n");
        assert_eq!(accepted.code, 0);
        assert!(
            accepted.stdout.contains("Changed needle"),
            "{}",
            accepted.stdout
        );
        assert_eq!(stored_coverage(root), "compact");
        assert_eq!(
            fs::read_to_string(root.join("config/slimetrail/config.toml")).unwrap(),
            "coverage = \"full\"\n"
        );
    }

    #[test]
    fn interactive_exact_queries_bypass_the_build_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        codex(root, "Gated needle");
        let entries = ["entries", "codex:sample"];
        let read = ["read", "codex:sample"];
        let cold = invoke(root, &entries, 0, "c\n");
        assert_eq!(cold.code, 0);
        assert_eq!(cold.prompt, "");
        assert_eq!(cold.stdout, "Gated needle\nSecond reply\n");
        let cold_read = invoke(root, &read, 0, "c\n");
        assert_eq!(cold_read.code, 0);
        assert_eq!(cold_read.prompt, "");
        assert!(cold_read.stdout.contains("Gated needle"));
        assert!(!root.join("config/slimetrail/config.toml").exists());
        published_then_changed(root);
        let changed = invoke(root, &entries, 0, "n\n");
        assert_eq!(changed.code, 0);
        assert_eq!(changed.prompt, "");
        assert_eq!(
            changed.stdout,
            "Changed needle that is not indexed yet\nSecond reply\n"
        );
        let changed_read = invoke(root, &read, 0, "n\n");
        assert_eq!(changed_read.code, 0);
        assert_eq!(changed_read.prompt, "");
        assert!(changed_read.stdout.contains("Changed needle"));
    }

    #[test]
    fn calendar_dates_follow_dst_and_days_remain_elapsed_duration() {
        let zone = TimeZone::get("Europe/Berlin").unwrap();
        for (date, hours) in [("2026-03-29", 23), ("2026-10-25", 25)] {
            let (start, end) = window(Some(date), Some(date), None, 0, &zone).unwrap();
            assert_eq!(end - start, hours * 3_600_000);
            let (start, end) = window(None, Some(date), Some(1), 0, &zone).unwrap();
            assert_eq!(end - start, 86_400_000);
        }
    }

    #[test]
    fn late_entry_failure_finalizes_partial_json() {
        let mut out = Vec::new();
        let code = write_entries(&mut out, true, |emit| {
            emit(Entry {
                session: "codex:synthetic".parse().unwrap(),
                index: 0,
                source_id: "item".into(),
                timestamp: Some(0),
                timestamp_raw: None,
                role: "user".into(),
                kind: Kind::Message,
                subtype: None,
                tool_name: None,
                automated: false,
                origin: slugline::EntryOrigin::Unknown,
                text: "synthetic text".into(),
                searchable: slimetrail::Searchable::Text,
            })?;
            Err(Error::Sqlite(rusqlite::Error::InvalidQuery))
        })
        .unwrap();
        assert_eq!(code, 2);
        let envelope: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(envelope["data"]["entries"][0]["text"], "synthetic text");
        assert_eq!(envelope["data"]["session"], serde_json::Value::Null);
        assert_eq!(envelope["incomplete"], true);
        assert_eq!(envelope["diagnostics"][0]["code"], "fatal");
    }

    #[test]
    fn early_entry_failure_leaves_envelope_to_error_handler() {
        let mut out = Vec::new();
        let result = write_entries(&mut out, true, |_| {
            Err(Error::Sqlite(rusqlite::Error::InvalidQuery))
        });
        assert!(result.is_err());
        assert_eq!(out, b"");
    }
}
