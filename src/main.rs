mod acp_client;
mod adapters;
mod attach;
mod catalog;
mod context;
mod dashboard;
mod diff;
#[cfg(test)]
mod eco_parity;
mod fusion;
#[cfg(test)]
mod fusion_route;
mod guard;
mod headless;
mod interactive;
mod kitty_setup;
mod limits;
mod private;
mod proc;
mod quotas;
mod refresh;
mod registry;
mod selector;
mod serve;
mod sessions;
mod snapshot;
mod supervisor;
mod theme;
mod view;
mod worktree;

use clap::{Parser, Subcommand};
use fusion::continuity::{self, Outcome, Record};
use registry::{AgentKind, Config};
use selector::{Decision, ManualChoice, Source};
use sessions::{DecisionRecord, RunRecord, Status, Store};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use supervisor::Style;

#[derive(Parser)]
#[command(
    name = "miso",
    args_conflicts_with_subcommands = true,
    version,
    about = "Miso — picks and supervises claude / codex / agy",
    long_about = "Miso — picks and supervises claude / codex / agy.\n\nWithout a sub-command: the Codex terminal UI, backed by Miso (`miso ui`). Every message is routed (request + remaining quotas) to the fitting agent and model. `miso embed` instead opens the chosen native CLI in an embedded terminal."
)]
struct Cli {
    /// Configuration file (else $MISO_CONFIG (or $SR_CONFIG), ./miso.toml, ~/.config/miso/config.toml)
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Resume a Codex session: without a value the most recent one, else its id (as `codex resume`)
    #[arg(short = 'r', long, num_args = 0..=1, default_missing_value = "last")]
    resume: Option<String>,
    /// Removed with the former built-in chat (pick a model in the Codex UI with /model)
    #[arg(long, hide = true)]
    agent: Option<String>,
    /// Work in a git worktree of this repository: `--worktree=NAME` creates or reopens that one,
    /// `--worktree` gives each new conversation its own
    #[arg(long, value_name = "NAME", num_args = 0..=1, require_equals = true, default_missing_value = "")]
    worktree: Option<String>,
    /// Quota-saving routing for this invocation (same as --tier eco), whatever [routing] says
    #[arg(long, global = true, conflicts_with = "tier")]
    eco: bool,
    /// Routing tier for this invocation: standard | high | max | eco, whatever [routing] says
    #[arg(long, global = true, value_name = "TIER")]
    tier: Option<String>,
    /// Initial prompt of the Codex UI
    #[arg(trailing_var_arg = true)]
    prompt: Vec<String>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

/// `--eco` / `--tier` override the `[routing]` section for this invocation.
fn apply_routing(cfg: &mut Config, eco: bool, tier: Option<&str>) -> Result<(), String> {
    let tier = match (tier, eco) {
        (Some(t), _) => t.parse::<fusion::Tier>()?,
        (None, true) => fusion::Tier::Eco,
        (None, false) => return Ok(()),
    };
    if tier.is_eco() {
        cfg.routing.mode = "eco".into();
    } else {
        cfg.routing.mode = "fusion".into();
        cfg.routing.tier = tier.to_string();
    }
    Ok(())
}

#[derive(Subcommand)]
enum Cmd {
    /// New task: pick a configuration, then run the agent
    #[command(
        after_long_help = "Review at the fusion tiers: with `--tier high|max` on the command line (or `[routing] headless_review = true`), a run\nthat wrote files in a git repository is read by a judge or by critics, then escalated or revised, as in the chat.\nA configured `tier = \"high\"` alone routes accordingly but never reviews. If a rejected draft is put back, its snapshot\nand the `git restore` command that brings it back are printed on stderr.\n\nExit codes:\n  0    finished: accepted, nothing to review, or only remarks (nit, low; medium beside an accept)\n  1    the main run failed\n  3    actionable issues (a reject, a revise of medium or more, or any critical or high) remain: no revision or escalation ran or finished\n  130  interrupted (Ctrl-C)"
    )]
    Run {
        /// Explicit profile (no selector call)
        #[arg(long)]
        profile: Option<String>,
        /// Explicit agent: claude | codex | antigravity (agy)
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        effort: Option<String>,
        /// Show stderr and unrecognized raw events
        #[arg(short, long)]
        verbose: bool,
        /// text: the agent's output as it comes. json: one object on stdout at the end (tier,
        /// pattern, plan, passes, final_text, changed_files, notes), progress on stderr
        #[arg(long, value_name = "FORMAT", default_value = "text", value_parser = ["text", "json"])]
        output_format: String,
        /// Write the token and cost totals, and those of each pass, to this file as JSON
        #[arg(long, value_name = "PATH")]
        usage_output_file: Option<PathBuf>,
        /// Run in a git worktree and leave it there (--worktree=NAME creates or reopens that one)
        #[arg(long, value_name = "NAME", num_args = 0..=1, require_equals = true, default_missing_value = "")]
        worktree: Option<String>,
        /// Request ("-" to read stdin)
        #[arg(required = true, num_args = 1.., trailing_var_arg = true)]
        prompt: Vec<String>,
    },
    /// Continue the current task: native resume, same configuration, no LLM call
    Continue {
        #[arg(short, long)]
        verbose: bool,
        #[arg(required = true, num_args = 1.., trailing_var_arg = true)]
        prompt: Vec<String>,
    },
    /// Native models of each CLI and the reasoning efforts they accept (cached 24 h)
    Models {
        /// Ask the CLIs again instead of using the cache
        #[arg(long)]
        refresh: bool,
    },
    /// Re-read the models every CLI offers (the /model list and the native model router's files)
    RefreshModels,
    /// Pick a session to resume in the Codex UI (same as `miso ui -- resume`)
    Sessions,
    /// Reopen a session in the Codex UI: without an id the most recent one of this folder
    Resume {
        /// Thread id (as printed when the UI exits)
        id: Option<String>,
    },
    /// Codex-compatible app-server backed by Miso's router (experimental): the stock Codex TUI
    /// connects with `codex --remote ws://127.0.0.1:PORT`
    Serve {
        /// Address to listen on (port 0: a free port, printed at start)
        #[arg(long, default_value = "ws://127.0.0.1:0", value_name = "ws://HOST:PORT")]
        listen: String,
    },
    /// Follow one agent of a served thread live, read-only: a subagent, a review pass or the main pass
    Attach {
        /// Thread id or a unique prefix (default: the newest thread of this folder)
        #[arg(long, value_name = "ID")]
        thread: Option<String>,
        /// Print the thread's agents and leave
        #[arg(long)]
        list: bool,
        /// With --list: JSON, one object per agent
        #[arg(long, requires = "list")]
        json: bool,
        /// Leave 3 seconds after the agent ends (else stay open until q)
        #[arg(long)]
        exit_on_end: bool,
        /// Agent id (as the agents panel shows it), `main`, or a number of --list; asks when omitted
        agent: Option<String>,
    },
    /// The Codex TUI as Miso's front-end: serves in-process, then runs `codex --remote` (what bare `miso` does)
    Ui {
        /// Work in a git worktree: --worktree=NAME creates or reopens it, --worktree gives each
        /// new conversation its own
        #[arg(long, value_name = "NAME", num_args = 0..=1, require_equals = true, default_missing_value = "")]
        worktree: Option<String>,
        /// Extra arguments for codex
        #[arg(last = true)]
        extra: Vec<String>,
    },
    /// The git worktrees Miso made for this repository (`miso worktree` alone lists them)
    Worktree {
        #[command(subcommand)]
        cmd: Option<WorktreeCmd>,
    },
    /// Embedded terminal: route the first request, then open the chosen native TUI (Ctrl-]: menu)
    Embed,
    /// Show the configuration the router would pick (quotas + selector), without running an agent
    Route {
        #[arg(required = true, num_args = 1.., trailing_var_arg = true)]
        prompt: Vec<String>,
    },
    /// State of the project's current task
    Status,
    /// Latest tasks of the project
    History {
        #[arg(short, default_value_t = 10)]
        n: usize,
    },
    /// What the local history says about the routing: per profile, pattern and kind of request
    Stats {
        /// Period to look at, in days
        #[arg(long, default_value_t = 30)]
        days: u64,
        /// Machine-readable output
        #[arg(long)]
        json: bool,
        /// Only the current project
        #[arg(long)]
        project: bool,
        /// Forget what the learning reads (backup in tasks.json.bak); asks first
        #[arg(long, conflicts_with_all = ["json", "project"])]
        reset: bool,
        /// With --reset: do not ask
        #[arg(long, requires = "reset")]
        yes: bool,
    },
    /// Profile catalogue and admissibility
    Profiles,
    /// Check installed CLIs, listable models and the selector
    Doctor,
    /// Look at a PDF, picture, markdown, CSV, source file or folder in the terminal (kitty graphics), or export PDF pages to PNG
    View(view::ViewArgs),
    /// Side-by-side diff of the uncommitted changes in nvim (0.12 or later), which can edit them; git's pager without it
    Diff {
        /// Compare HEAD with the index instead of with the working tree
        #[arg(long)]
        staged: bool,
        /// Folder of the repository (default: the current one)
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Only print the names of the changed files
        #[arg(long)]
        list: bool,
        /// Only these files or folders
        paths: Vec<PathBuf>,
    },
    /// Write the kitty configuration `miso view` and the drop-down terminal use (with backups)
    KittySetup {
        /// Show what would be written, change nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// TUI dashboard (vim keys): claude/codex/agy quotas, usage per model, routing, history
    Dash {
        /// Do not query `claude -p /usage` or `agy -p /quota` (last known values only)
        #[arg(long)]
        no_live: bool,
        /// Print a text snapshot instead of the interactive UI
        #[arg(long)]
        once: bool,
        /// With --once: the whole period instead of 7 days
        #[arg(long)]
        all_time: bool,
        #[arg(long, default_value_t = 140)]
        width: u16,
        #[arg(long, default_value_t = 40)]
        height: u16,
        /// With --once: view to print (1 overview · 2 quotas · 3 models · 4 runs · 5 routing)
        #[arg(long, default_value_t = 1)]
        view: usize,
    },
}

#[derive(Subcommand)]
enum WorktreeCmd {
    /// Name, branch, base, state and folder of each
    List,
    /// Print the folder of one
    Path { name: String },
    /// What it changed since its base, uncommitted and new files included
    Diff { name: String },
    /// Merge its branch into the base branch, checked out and clean here (git merge --no-ff)
    Merge {
        name: String,
        /// Commit its uncommitted files with this message first
        #[arg(long, value_name = "MESSAGE")]
        commit: Option<String>,
    },
    /// Remove it and its branch; refuses when work would be lost
    Remove {
        name: String,
        /// Remove even with uncommitted files or unmerged commits
        #[arg(long)]
        force: bool,
    },
    /// Push its branch and open a pull request with `gh`; asks first
    Pr {
        name: String,
        #[arg(long, requires = "body")]
        title: Option<String>,
        #[arg(long, requires = "title")]
        body: Option<String>,
        /// Title and body from the commits
        #[arg(long, conflicts_with_all = ["title", "body"], required_unless_present = "title")]
        fill: bool,
        /// Do not ask
        #[arg(long)]
        yes: bool,
    },
}

/// The folder of Miso's worktrees.
fn worktrees_home() -> PathBuf {
    worktree::home(&sessions::default_dir())
}

/// The UI, in the worktree `--worktree` asks for.
fn run_ui(mut cfg: Config, cwd: &Path, flag: Option<&str>, extra: &[String]) -> Result<ExitCode, String> {
    let home = worktrees_home();
    match flag {
        None => serve::ui::run(cfg, cwd.to_path_buf(), extra),
        Some("") => {
            worktree::check(&home, cwd)?;
            cfg.chat.worktree = "always".into();
            serve::ui::run(cfg, cwd.to_path_buf(), extra)
        }
        Some(name) => {
            let w = worktree::open(&home, cwd, Some(name), None)?;
            eprintln!("miso: {}", w.summary());
            let code = serve::ui::run(cfg, w.cwd.clone(), extra);
            eprintln!("miso: worktree {name} kept at {} · merge: miso worktree merge {name}", w.path.display());
            code
        }
    }
}

fn worktree_command(cmd: WorktreeCmd, cwd: &Path, st: &Style) -> Result<ExitCode, String> {
    use std::io::{BufRead, IsTerminal, Write};
    let home = worktrees_home();
    match cmd {
        WorktreeCmd::List => {
            let all = worktree::list(&home, cwd)?;
            if all.is_empty() {
                println!("No Miso worktree for this repository.");
            }
            for w in all {
                let base = w.meta.base_branch.clone().unwrap_or_else(|| adapters::short(&w.meta.base_commit, 12));
                let state = match w.state {
                    None => "folder gone".to_string(),
                    Some((0, 0)) => "clean".to_string(),
                    Some((dirty, ahead)) => format!("{dirty} uncommitted, {ahead} commit(s)"),
                };
                println!("{}  {}  from {base}  {state}  {}", st.bold(&w.meta.name), w.meta.branch, st.dim(&w.path.display().to_string()));
            }
        }
        WorktreeCmd::Path { name } => println!("{}", worktree::path(&home, cwd, &name)?.display()),
        WorktreeCmd::Diff { name } => {
            let out = worktree::diff(&home, cwd, &name, std::io::stdout().is_terminal())?;
            // a closed pipe (`| head`) is not an error
            let _ = std::io::stdout().write_all(&out);
        }
        WorktreeCmd::Merge { name, commit } => println!("{}", worktree::merge(&home, cwd, &name, commit.as_deref())?),
        WorktreeCmd::Remove { name, force } => println!("{}", worktree::remove(&home, cwd, &name, force)?),
        WorktreeCmd::Pr { name, title, body, fill, yes } => {
            let pr = worktree::pr_plan(&home, cwd, &name)?;
            let mut extra: Vec<&str> = vec![];
            if fill {
                extra.push("--fill");
            }
            if let (Some(t), Some(b)) = (&title, &body) {
                extra.extend(["--title", t.as_str(), "--body", b.as_str()]);
            }
            println!("Will push {} to {}, then open a pull request into {}.", pr.branch, pr.remote, pr.base);
            if !yes {
                if !std::io::stdin().is_terminal() {
                    return Err("`miso worktree pr` asks for confirmation: run it in a terminal or add --yes".into());
                }
                print!("Continue? [y/N] ");
                let _ = std::io::stdout().flush();
                let mut line = String::new();
                let _ = std::io::stdin().lock().read_line(&mut line);
                if !matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                    println!("Nothing changed.");
                    return Ok(ExitCode::SUCCESS);
                }
            }
            worktree::pr_run(&pr, &extra)?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    sessions::migrate_old_dirs();
    match real_main(cli) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("{} {e}", Style::detect().red("miso: error:"));
            ExitCode::from(2)
        }
    }
}

/// The user's own configuration file, whether it exists or not.
fn global_config() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("miso/config.toml"))
}

/// The configuration in force, and what was ignored of a project's own file (see
/// `Config::load_project`). A file named by the user (`--config`, `$MISO_CONFIG`) is theirs.
fn load_config(explicit: Option<&Path>, project_root: &Path) -> Result<(Config, Option<String>), String> {
    if let Some(p) = explicit.map(PathBuf::from).or_else(|| sessions::env_pref("CONFIG").map(PathBuf::from)) {
        return Ok((Config::load(&p)?, None));
    }
    let global = global_config().ok_or("HOME is not set")?;
    // ./smart-router.toml: the project's former name
    for name in ["miso.toml", "smart-router.toml"] {
        let local = project_root.join(name);
        if local.is_file() {
            let (cfg, ignored) = Config::load_project(&local, Some(&global).filter(|g| g.is_file()).map(PathBuf::as_path))?;
            let note = (!ignored.is_empty()).then(|| {
                format!(
                    "{} belongs to the project, ignored in it: {}. To allow them, put them in {}, or name the file with --config",
                    local.display(),
                    ignored.join(", "),
                    global.display()
                )
            });
            return Ok((cfg, note));
        }
    }
    if global.is_file() {
        return Ok((Config::load(&global)?, None));
    }
    Err(format!("no configuration found. Copy config.example.toml to {} (or ./miso.toml, or --config)", global.display()))
}

fn read_prompt(parts: Vec<String>) -> Result<String, String> {
    let p = parts.join(" ");
    let p = if p == "-" {
        let mut s = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut s).map_err(|e| e.to_string())?;
        s
    } else {
        p
    };
    if p.trim().is_empty() {
        return Err("empty request".into());
    }
    Ok(p)
}

fn real_main(cli: Cli) -> Result<ExitCode, String> {
    let cwd = std::env::current_dir().map_err(|e| format!("cannot read the current directory: {e}"))?;
    let (root, _) = context::project_root(&cwd);
    let project = root.display().to_string();
    let st = Style::detect();
    let (config_arg, eco, tier_arg) = (cli.config.clone(), cli.eco, cli.tier.clone());
    let load_cfg = || {
        let (mut cfg, note) = load_config(config_arg.as_deref(), &root)?;
        if let Some(n) = note {
            eprintln!("{}", st.yellow(&format!("warning: {n}")));
        }
        apply_routing(&mut cfg, eco, tier_arg.as_deref())?;
        Ok::<Config, String>(cfg)
    };
    let open_store = || -> Result<Store, String> {
        let s = Store::open(&sessions::default_dir())?;
        if let Some(w) = &s.warning {
            eprintln!("{}", st.yellow(&format!("warning: {w}")));
        }
        Ok(s)
    };

    match cli.cmd {
        None => {
            if cli.agent.is_some() {
                return Err("--agent went away with the former built-in chat: pick the model in the Codex UI (/model)".into());
            }
            let mut extra = Vec::new();
            match cli.resume.as_deref() {
                None => {}
                Some("last") => extra.extend(["resume".to_string(), "--last".to_string()]),
                Some(id) => extra.extend(["resume".to_string(), id.to_string()]),
            }
            if !cli.prompt.is_empty() {
                extra.push(cli.prompt.join(" "));
            }
            run_ui(load_cfg()?, &cwd, cli.worktree.as_deref(), &extra)
        }
        Some(Cmd::Worktree { cmd }) => worktree_command(cmd.unwrap_or(WorktreeCmd::List), &cwd, &st),
        Some(Cmd::RefreshModels) => {
            let cfg = load_cfg()?;
            for b in refresh::run_real(&cfg) {
                println!("{}", st.bold(&b.title));
                for n in &b.notes {
                    println!("  {}", if n.starts_with('✗') { st.red(n) } else { st.dim(n) });
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Some(Cmd::Models { refresh }) => {
            let cfg = load_cfg()?;
            let cat = catalog::load(&cfg, refresh);
            for kind in [AgentKind::Claude, AgentKind::Codex, AgentKind::Antigravity] {
                let ms: Vec<_> = cat.models.iter().filter(|m| m.agent == kind).collect();
                if ms.is_empty() {
                    continue;
                }
                println!("{}", st.bold(&kind.to_string()));
                for m in ms {
                    let efforts = if m.efforts.is_empty() {
                        "(effort in the model id)".to_string()
                    } else {
                        m.efforts
                            .iter()
                            .map(|e| if m.default_effort.as_deref() == Some(e.as_str()) { format!("{e}*") } else { e.clone() })
                            .collect::<Vec<_>>()
                            .join(" ")
                    };
                    println!("  {:<28}{} {efforts}", m.id, if m.default { " ◆" } else { "  " });
                }
            }
            for e in &cat.errors {
                println!("{}", st.yellow(&format!("! {e}")));
            }
            acp_report(&st, &cfg, &cwd, true);
            println!("{}", st.dim(&format!("◆ CLI default · * default effort · listed {} · use: miso run --agent <a> --model <m> --effort <e>, or /model a/m/e in miso", sessions::fmt_ts(cat.fetched_at))));
            Ok(ExitCode::SUCCESS)
        }
        Some(Cmd::Resume { id }) => {
            let args = match id {
                Some(id) => vec!["resume".to_string(), id],
                None => vec!["resume".to_string(), "--last".to_string()],
            };
            serve::ui::run(load_cfg()?, cwd.clone(), &args)
        }
        Some(Cmd::Attach { thread, list, json, exit_on_end, agent }) => {
            attach::run(attach::Args { thread, target: agent, list, json, exit_on_end }, &cwd, &sessions::default_dir().join("serve"))
        }
        Some(Cmd::Sessions) => serve::ui::run(load_cfg()?, cwd.clone(), &["resume".to_string()]),
        Some(Cmd::Serve { listen }) => {
            let cfg = load_cfg()?;
            let token = serve::new_token();
            let server = serve::Server::start(cfg, &listen, cwd.clone(), sessions::default_dir().join("serve"), token.clone())?;
            // a closed stdout (a launcher that read the first line only) must not end the server
            use std::io::Write as _;
            let mut out = std::io::stdout();
            let _ = writeln!(out, "miso serve: listening on ws://{}", server.addr);
            let _ =
                writeln!(out, "connect with: MISO_TOKEN={token} codex --remote ws://{} --remote-auth-token-env MISO_TOKEN", server.addr);
            let _ = out.flush();
            // Ctrl-C or SIGTERM: stop the agents (they run in their own process groups) before leaving
            let sh = server.shared();
            let handler_sh = sh.clone();
            let _ = ctrlc::set_handler(move || {
                serve::shutdown(&handler_sh);
                std::process::exit(130);
            });
            server.wait();
            // the accept loop ended because of the signal: leave only once the agents are gone
            serve::shutdown(&sh);
            Ok(ExitCode::SUCCESS)
        }
        Some(Cmd::Ui { worktree, extra }) => run_ui(load_cfg()?, &cwd, worktree.as_deref(), &extra),
        Some(Cmd::Embed) => {
            use std::io::IsTerminal;
            if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
                return Err("`miso embed` needs a terminal".into());
            }
            let cfg = load_cfg()?;
            interactive::run(interactive::Env { cfg, cwd: cwd.clone(), project })?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Cmd::Run { profile, agent, model, effort, verbose, output_format, usage_output_file, worktree: flag, prompt }) => {
            let prompt = read_prompt(prompt)?;
            let cfg = load_cfg()?;
            let manual = ManualChoice { profile, agent, model, effort };
            let mut outp =
                RunOut { explicit_tier: tier_arg.is_some(), json: output_format == "json", usage_file: usage_output_file, worktree: None };
            let Some(name) = flag else {
                let _held = worktree::hold(&worktrees_home(), &cwd)?;
                return run_task(&cfg, &cwd, &project, &st, &prompt, &manual, verbose, &outp, &open_store);
            };
            let w = worktree::open(&worktrees_home(), &cwd, Some(name.as_str()).filter(|n| !n.is_empty()), None)?;
            eprintln!("{}", st.dim(&format!("  ◆ {}", w.summary())));
            outp.worktree = Some(serde_json::json!({"name": w.name, "path": w.path, "branch": w.branch}));
            let _held = worktree::hold(&worktrees_home(), &w.cwd)?;
            // the task belongs to the worktree: `miso continue` must be run there
            let project = w.path.display().to_string();
            let code = run_task(&cfg, &w.cwd, &project, &st, &prompt, &manual, verbose, &outp, &open_store);
            eprintln!("◆ worktree {}", w.name);
            eprintln!("  path:     {}", w.path.display());
            eprintln!("  branch:   {}", w.branch);
            eprintln!("  merge:    miso worktree merge {} --commit \"<message>\"", w.name);
            eprintln!("  continue: cd {} && miso continue \"<message>\"", w.cwd.display());
            code
        }
        Some(Cmd::Continue { verbose, prompt }) => {
            let _held = worktree::hold(&worktrees_home(), &cwd)?;
            let prompt = read_prompt(prompt)?;
            let store = open_store()?;
            let task = store.latest_for(&project).ok_or_else(|| format!("no task recorded for {project} — use `miso run`"))?.clone();
            let Some(session) = task.native_session_id.clone() else {
                return Err(format!(
                    "cannot resume: task {} has no native session id (the agent did not provide one). Start a new task with `miso run`.",
                    task.id
                ));
            };
            let cfg = load_cfg()?;
            println!(
                "{} {}  {}",
                st.bold("↻ Resume:"),
                task.profile.label(),
                st.dim(&format!("[{} · session {session} · no selector call]", task.profile.id))
            );
            launch(&cfg, store, &task.id, &prompt, Some(session), verbose, &cwd, supervisor::Show::Stdout).map(|r| r.0)
        }
        Some(Cmd::Route { prompt }) => {
            let prompt = read_prompt(prompt)?;
            let cfg = load_cfg()?;
            // the notes are printed here, minus the signals and the required class: the plan block below says them
            let (decision, notes) = decide(&cfg, &cwd, &prompt, &ManualChoice::default(), false)?;
            for n in notes.iter().filter(|n| !n.starts_with("signals:") && !n.starts_with("required class:")) {
                eprintln!("{}", st.dim(&format!("  {n}")));
            }
            print_decision(&st, &decision, supervisor::Show::Stdout);
            let tier = fusion::Tier::from_config(&cfg.routing);
            println!("  Tier: {}", tier.label());
            let signals = fusion::signals::signals(&prompt, 0);
            let learned = (cfg.routing.learn && !tier.is_eco()).then(load_learned).flatten();
            let pick = |p: fusion::Pattern| fusion::preview::pick_roster(&cfg, &decision.profile, p, tier, learned.as_ref());
            let (required, required_rule) = fusion::policy::class_in(&cfg.table, &signals, tier);
            let plan = fusion::preview::Input {
                tier,
                required,
                required_rule: &required_rule,
                table: &cfg.table,
                signals: &signals,
                main_id: &decision.profile.id,
                main_class: decision.profile.class,
                min_lines: cfg.routing.review_min_lines,
                pick: &pick,
            };
            for l in fusion::preview::lines(&plan) {
                println!("{}", st.dim(&l));
            }
            print_cooldowns(&st, &fusion::health::Health::load_default());
            if let Some(w) = adapters::profile_permission_warning(&cfg, &decision.profile, &cfg.chat.permissions) {
                println!("  {}", st.yellow(&format!("Permissions: {w}")));
            }
            Ok(ExitCode::SUCCESS)
        }
        Some(Cmd::Status) => {
            let store = open_store()?;
            match store.latest_for(&project) {
                None => println!("No task for {project}."),
                Some(t) => print_status(&st, t, load_cfg().ok().as_ref()),
            }
            Ok(ExitCode::SUCCESS)
        }
        Some(Cmd::History { n }) => {
            let store = open_store()?;
            for t in store.history(&project, n) {
                let last = t.runs.last();
                println!(
                    "{}  {}  {:<11} {}  {}",
                    t.id,
                    sessions::fmt_ts(t.created_at),
                    t.status.to_string(),
                    t.profile.id,
                    last.and_then(|r| r.summary.as_deref()).map(|s| adapters::short(s, 60)).unwrap_or_default()
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Some(Cmd::Stats { reset: true, yes, .. }) => {
            let mut store = open_store()?;
            let n = store.tasks().len();
            if !yes {
                use std::io::{BufRead, IsTerminal, Write};
                if !std::io::stdin().is_terminal() {
                    return Err("`miso stats --reset` asks for confirmation: run it in a terminal or add --yes".into());
                }
                print!("Forget the {n} recorded task(s) the routing learns from? A copy stays in tasks.json.bak. [y/N] ");
                let _ = std::io::stdout().flush();
                let mut line = String::new();
                let _ = std::io::stdin().lock().read_line(&mut line);
                if !matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                    println!("Nothing changed.");
                    return Ok(ExitCode::SUCCESS);
                }
            }
            let bak = store.backup()?;
            let (removed, kept) = store.reset_learning();
            store.save()?;
            match bak {
                Some(b) => println!(
                    "{removed} task(s) forgotten, {kept} kept (the latest of each project, so `miso continue` works). Backup: {}",
                    b.display()
                ),
                None => println!("No history to forget."),
            }
            Ok(ExitCode::SUCCESS)
        }
        Some(Cmd::Stats { days, json, project: only_here, .. }) => {
            let store = open_store()?;
            let s = fusion::stats::aggregate(store.tasks(), sessions::now(), days, only_here.then_some(project.as_str()));
            if json {
                println!("{}", serde_json::to_string_pretty(&s).map_err(|e| e.to_string())?);
            } else {
                print!("{}", fusion::stats::render(&s, &|t| st.bold(t)));
            }
            Ok(ExitCode::SUCCESS)
        }
        Some(Cmd::Profiles) => {
            let cfg = load_cfg()?;
            let store = open_store().ok();
            let exe_ok = |k: AgentKind| registry::resolve_exe(cfg.cli.for_agent(k)).is_some();
            let adm = registry::filter_admissible(&cfg, &exe_ok);
            for p in &cfg.profiles {
                let excluded = adm.excluded.iter().find(|(e, _)| e.id == p.id).map(|(_, w)| w.clone());
                let mark = if excluded.is_some() { st.red("✗") } else { st.green("✓") };
                let refm = if p.id == cfg.reference { " (reference)" } else { "" };
                println!("{mark} {}{refm}  {}", st.bold(&p.id), p.label());
                if let Some(w) = excluded {
                    println!("    not admissible: {w}");
                }
                println!(
                    "    declared: {}{}",
                    if p.strengths.is_empty() { "unknown".into() } else { p.strengths.join(", ") },
                    p.notes.as_deref().map(|n| format!(" — {n}")).unwrap_or_default()
                );
                println!("    cost estimate: {}", p.cost_tier.as_deref().unwrap_or("unknown"));
                println!("    class: {}{}", p.class, if p.class_defaulted { " (default)" } else { "" });
                let obs = store.as_ref().map(|s| s.observations(&p.id)).unwrap_or_default();
                println!("    observed locally (technical ends): {} finished, {} failed, {} interrupted", obs.0, obs.1, obs.2);
                println!("    model availability: not checked (see `miso doctor`)");
            }
            Ok(ExitCode::SUCCESS)
        }
        Some(Cmd::View(args)) => view::run(args),
        Some(Cmd::KittySetup { dry_run }) => kitty_setup::run(dry_run),
        Some(Cmd::Diff { staged, dir, list, paths }) => diff::run(dir, staged, list, paths),
        Some(Cmd::Dash { no_live, once, all_time, width, height, view }) => {
            // works without a configuration (default CLI names, no unused profiles listed)
            let (profiles, cli_paths) = load_cfg().map(|c| (c.profiles, c.cli)).unwrap_or_default();
            if once || !std::io::IsTerminal::is_terminal(&std::io::stdout()) {
                print!("{}", dashboard::snapshot(project, profiles, cli_paths, !no_live, width, height, all_time, view));
            } else {
                dashboard::run(project, profiles, cli_paths, !no_live)?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Some(Cmd::Doctor) => {
            let cfg = load_cfg()?;
            doctor(&st, &cfg);
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// Choose the configuration: explicit choice as is; otherwise deterministic filter
/// (executable present, quota not exhausted), then one call to the selector, which sees
/// each candidate's remaining quota. Returns the decision and notes to display.
pub(crate) fn decide(
    cfg: &Config,
    cwd: &Path,
    prompt: &str,
    manual: &ManualChoice,
    announce: bool,
) -> Result<(Decision, Vec<String>), String> {
    decide_with(cfg, cwd, prompt, manual, announce, None, fusion::Tier::from_config(&cfg.routing), &fusion::Input::default())
}

/// The terminal behind stdin is gone (window closed, hung up): a TUI loop must quit.
/// SIGHUP does not always reach us, and a hung-up terminal makes `event::poll` return
/// at once, so a loop that keeps going spins a core at 100 %.
pub(crate) fn term_gone() -> bool {
    if TTY_HUNG_UP.load(std::sync::atomic::Ordering::SeqCst) {
        return true;
    }
    let mut t = std::mem::MaybeUninit::<libc::termios>::uninit();
    // SAFETY: tcgetattr only writes the termios it is given.
    unsafe { libc::tcgetattr(libc::STDIN_FILENO, t.as_mut_ptr()) != 0 }
}

/// Set once `poll_input` saw the terminal hang up.
static TTY_HUNG_UP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `event::poll` for the TUI loops, safe against a terminal that goes away.
///
/// crossterm (0.28 and 0.29) must never be left waiting on a hung-up tty: its read loop
/// only stops on `WouldBlock`, so the EOF / EIO of a closed terminal makes `event::poll`
/// spin a core at 100 % without ever returning, and the loop's `term_gone` check (and the
/// SIGHUP / SIGTERM flag set by `ctrlc`) is never looked at again. So the waiting is done
/// here with poll(2) on stdin (the fd crossterm reads when stdin is a tty) and crossterm is
/// only asked with a zero timeout, once stdin is known to be alive. On hang-up this sleeps
/// `timeout`, returns `false` and `term_gone` reports it.
pub(crate) fn poll_input(timeout: std::time::Duration) -> std::io::Result<bool> {
    use ratatui::crossterm::event;
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    start_tty_watchdog();
    let hung = |p: &libc::pollfd| p.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0;
    let mut p = libc::pollfd { fd: libc::STDIN_FILENO, events: libc::POLLIN, revents: 0 };
    let mut gone = TTY_HUNG_UP.load(Ordering::SeqCst);
    if !gone {
        // SAFETY: poll(2) on one pollfd we own.
        let r = unsafe { libc::poll(&mut p, 1, 0) };
        gone = r > 0 && (hung(&p) || term_gone());
    }
    if !gone {
        // events crossterm already parsed, or input already there
        if event::poll(Duration::ZERO)? {
            return Ok(true);
        }
        if timeout.is_zero() {
            return Ok(false);
        }
        p.revents = 0;
        let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
        // SAFETY: as above.
        let r = unsafe { libc::poll(&mut p, 1, ms) };
        gone = r > 0 && (hung(&p) || term_gone());
        if !gone {
            // input, a timeout, or a signal (resize): crossterm sorts it out without waiting
            return event::poll(Duration::ZERO);
        }
    }
    TTY_HUNG_UP.store(true, Ordering::SeqCst);
    std::thread::sleep(timeout);
    Ok(false)
}

/// Last resort if the main thread is nevertheless stuck (hang-up landing between the
/// poll(2) above and crossterm's read): once the terminal has been gone for 10 s and we are
/// still alive, leave. Agents run in their own process group and lose their pipes with us.
fn start_tty_watchdog() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        use std::time::Duration;
        let _ = std::thread::Builder::new().name("tty-watchdog".into()).spawn(|| {
            let mut since: Option<std::time::Instant> = None;
            loop {
                std::thread::sleep(Duration::from_secs(1));
                if term_gone() {
                    if since.get_or_insert_with(std::time::Instant::now).elapsed() > Duration::from_secs(10) {
                        // SAFETY: immediate exit; nothing left to draw on, the main thread is stuck.
                        unsafe { libc::_exit(129) };
                    }
                } else {
                    since = None;
                }
            }
        });
    });
}

/// The agent holding the conversation, for `decide_with`.
#[derive(Clone)]
pub(crate) struct Prefer {
    pub agent: AgentKind,
    /// keep exactly this configuration (a continuation such as "ok", "continue")
    pub keep: Option<registry::Profile>,
    /// stay only while the agent has at least this share of quota left (0..1)
    pub min_left: f64,
    /// `/lock`: only this model family of `agent` (None = the CLI's default model), whatever
    /// its quota; the selector still picks the reasoning effort
    pub lock: Option<Option<String>>,
}

/// What `decide_with` needs from the machine, replaceable in tests.
pub(crate) struct Deps<'a> {
    /// Is the CLI of this agent installed?
    pub exe_ok: &'a dyn Fn(AgentKind) -> bool,
    /// Read the quotas of these agents.
    pub gather: &'a dyn Fn(&Config, &[AgentKind]) -> Vec<quotas::AgentQuota>,
    /// Use this instead of the configured selector (CLI chain or API).
    pub llm: Option<selector::LlmFn<'a>>,
    /// Agents on cooldown after a failure: kept out of every tier, eco included.
    pub health: &'a fusion::health::Health,
    /// The clock (unix seconds) the cooldowns are read against.
    pub now: u64,
    /// What the local history taught (`routing.learn`): fusion tiers only, eco never reads it.
    pub learned: Option<&'a fusion::learn::Learned>,
}

/// `decide`, staying on the agent that holds the conversation when it can: switching agent
/// loses its native memory (the next one only gets an excerpt), so the selector then only
/// chooses among that agent's models and efforts. `tier` is the routing mode: for now every
/// tier takes the eco path (the fusion tiers will add review passes around it).
#[allow(clippy::too_many_arguments)]
pub(crate) fn decide_with(
    cfg: &Config,
    cwd: &Path,
    prompt: &str,
    manual: &ManualChoice,
    announce: bool,
    prefer: Option<&Prefer>,
    tier: fusion::Tier,
    input: &fusion::Input,
) -> Result<(Decision, Vec<String>), String> {
    let exe_ok = |k: AgentKind| registry::resolve_exe(cfg.cli.for_agent(k)).is_some();
    if let Some(r) = decide_manual(cfg, manual, &exe_ok) {
        return r;
    }
    // every native model is a candidate, with the efforts it accepts (cached catalogue)
    // (`routing.catalog = "off"`: only the configured profiles; `augment`/`add_model` honour it)
    let mut full = cfg.clone();
    let cat = catalog::load(cfg, false);
    catalog::augment(&mut full, &cat);
    // locked on an older model (not routed to otherwise): it gets its profile now
    if let Some((agent, Some(m))) = prefer.and_then(|pr| pr.lock.as_ref().map(|m| (pr.agent, m))) {
        if let Some(info) = cat.find(agent, Some(m)) {
            catalog::add_model(&mut full, &info.clone());
        }
    }
    let health = fusion::health::Health::load_default();
    let learned = (cfg.routing.learn && !tier.is_eco()).then(|| input.learned.clone().or_else(load_learned)).flatten();
    let deps = Deps {
        exe_ok: &exe_ok,
        gather: &limits::gather_cached,
        llm: None,
        health: &health,
        now: sessions::now(),
        learned: learned.as_ref(),
    };
    decide_auto_in(&full, cwd, prompt, announce, prefer, &deps, tier, input)
}

/// The lessons of the last 30 days of local history (None when the file cannot be read).
pub(crate) fn load_learned() -> Option<fusion::learn::Learned> {
    let store = Store::open(&sessions::default_dir()).ok()?;
    Some(fusion::learn::learned(store.tasks(), sessions::now(), fusion::learn::WINDOW_DAYS))
}

/// An explicit choice (`--agent`, `--model`, `--profile`…) bypasses the routing.
fn decide_manual(
    cfg: &Config,
    manual: &ManualChoice,
    exe_ok: &dyn Fn(AgentKind) -> bool,
) -> Option<Result<(Decision, Vec<String>), String>> {
    manual.is_set().then(|| selector::resolve_manual(cfg, manual, &exe_ok).map(|d| (d, vec![])))
}

/// The automatic routing without conversation input.
#[cfg(test)]
fn decide_auto(
    full: &Config,
    cwd: &Path,
    prompt: &str,
    announce: bool,
    prefer: Option<&Prefer>,
    deps: &Deps,
    tier: fusion::Tier,
) -> Result<(Decision, Vec<String>), String> {
    decide_auto_in(full, cwd, prompt, announce, prefer, deps, tier, &fusion::Input::default())
}

/// The automatic routing: admissibility, quota exclusion, sticky agent or lock, then selection.
/// Eco keeps its own path untouched; the fusion tiers go through `fusion::policy`.
#[allow(clippy::too_many_arguments)]
fn decide_auto_in(
    full: &Config,
    cwd: &Path,
    prompt: &str,
    announce: bool,
    prefer: Option<&Prefer>,
    deps: &Deps,
    tier: fusion::Tier,
    input: &fusion::Input,
) -> Result<(Decision, Vec<String>), String> {
    let say = |m: &str| {
        if announce {
            eprintln!("{}", Style::detect().dim(m));
        }
    };
    let ctx = context::inspect(cwd);
    let (mut candidates, mut notes) = admissible(full, deps.exe_ok);
    let mut cfg = full.clone();
    apply_health(&mut cfg, &mut candidates, &mut notes, deps, &input.exclude)?;
    let quotas = apply_quota(&mut cfg, &mut candidates, &mut notes, deps, &say);
    let locked = prefer.and_then(|pr| pr.lock.as_ref().map(|m| (pr, m)));
    let fusion_tier = !tier.is_eco();
    let kept = match (locked, prefer) {
        (Some((pr, model)), _) => apply_lock(&mut cfg, &mut candidates, &mut notes, pr, model),
        // fusion: only a continuation keeps the exact profile here; the policy handles the rest
        (None, Some(pr)) if !fusion_tier || pr.keep.is_some() => apply_sticky(&mut cfg, &mut candidates, &mut notes, pr, &quotas),
        (None, _) => None,
    };
    if let Some(d) = kept {
        return Ok((d, notes));
    }
    if fusion_tier && locked.is_none() {
        return route_fusion(&mut cfg, &candidates, prompt, &ctx.summary(), &quotas, deps, notes, announce, &say, tier, prefer, input);
    }
    let fx = (fusion_tier).then(|| fusion_ctx(&cfg.table, prompt, tier, input));
    select(&cfg, &candidates, prompt, &ctx.summary(), &quotas, deps, &mut notes, announce, &say, fx.as_ref())
}

/// Signals and required class of a request, with the conversation input.
fn fusion_ctx(table: &fusion::table::Table, prompt: &str, tier: fusion::Tier, input: &fusion::Input) -> FusionCtx {
    let signals = fusion::signals::signals_after(prompt, input.changed_files, &input.exchanges);
    let (required, _) = fusion::policy::class_in(table, &signals, tier);
    FusionCtx { signals, required, exchanges: input.exchanges.clone() }
}

/// What the selector call of a fusion tier needs besides the candidates.
struct FusionCtx {
    signals: fusion::signals::Signals,
    required: fusion::Class,
    exchanges: Vec<fusion::Exchange>,
}

/// The fusion path: rules, then capability / sticky / cheapest class / soft quota, then the
/// selector among what is left. Lock and the quota exclusion were applied by the caller.
#[allow(clippy::too_many_arguments)]
fn route_fusion(
    cfg: &mut Config,
    candidates: &[&registry::Profile],
    prompt: &str,
    summary: &str,
    quotas: &[quotas::AgentQuota],
    deps: &Deps,
    mut notes: Vec<String>,
    announce: bool,
    say: &dyn Fn(&str),
    tier: fusion::Tier,
    prefer: Option<&Prefer>,
    input: &fusion::Input,
) -> Result<(Decision, Vec<String>), String> {
    // a configured rule is an explicit wish: it wins over the class policy
    if let Some(d) = selector::resolve_rule(cfg, candidates, prompt) {
        notes.push(format!("tier {tier}: rule applied before the capability policy"));
        return Ok((d, notes));
    }
    let fx = fusion_ctx(&cfg.table, prompt, tier, input);
    let quota_left = |p: &registry::Profile| limits::for_profile(p, quotas).map(|q| q.min_remaining);
    // continuity: keep the agent holding the conversation, or switch (its rule says why)
    let cont = prefer.filter(|_| cfg.routing.continuity == "on").map(|pr| {
        let cx = continuity_ctx(cfg, candidates, &quota_left, pr, &fx, deps, input);
        (pr.agent, cfg.table.continuity(&cx), cx)
    });
    let holder = prefer.map(|pr| {
        let mine = candidates.iter().find(|p| p.agent == pr.agent);
        let left = mine.and_then(|p| quota_left(p));
        let min_left = if cont.is_some() { cfg.routing.switch_min_quota_pct / 100.0 } else { pr.min_left };
        let leaving = cont.as_ref().filter(|(_, h, _)| matches!(h.outcome, Outcome::SwitchFailure | Outcome::SwitchQuota));
        let eligible = mine.is_some() && left.is_none_or(|l| l >= min_left) && leaving.is_none();
        let left_note = (mine.is_some() && !eligible).then(|| match leaving {
            Some((_, h, _)) if h.outcome == Outcome::SwitchFailure => {
                format!("left {}: {}, another agent takes over with an excerpt", agent_label(pr.agent), h.reason)
            }
            _ => format!(
                "left {}: under {:.0} % quota left ({:.0} %), another agent takes over with an excerpt",
                agent_label(pr.agent),
                min_left * 100.0,
                left.unwrap_or(0.0) * 100.0
            ),
        });
        fusion::policy::Holder { agent: pr.agent, eligible, left_note }
    });
    notes.push(format!("signals: {}", fx.signals.line()));
    let n = fusion::policy::narrow_in(&cfg.table, candidates, &fx.signals, tier, cfg.avoid_below_pct / 100.0, &quota_left, holder.as_ref());
    notes.push(format!("required class: {} (rule {})", n.required, n.required_rule));
    let tokens = input.holder_ctx.0;
    if let Some((agent, hit, cx)) = cont.as_ref().filter(|(_, h, _)| h.outcome == Outcome::Keep) {
        let mine: Vec<&registry::Profile> = candidates
            .iter()
            .copied()
            .filter(|p| p.agent == *agent && (p.roles.is_empty() || p.roles.contains(&fusion::Role::Main)))
            .collect();
        if let Some(p) = keep_profile(cfg, &mine, n.required, input.holder_profile.as_deref(), cx.holder_capable) {
            notes.push(format!("continuity: keep {} (rule {}): {}", agent_label(*agent), hit.rule, hit.reason));
            if !cx.holder_capable {
                notes.push(format!(
                    "{} is below the required class {} and delegates to its native subagents",
                    agent_label(*agent),
                    n.required
                ));
            }
            notes.extend(n.notes);
            let saved = if cx.holder_capable { n.candidates.len() > 1 } else { candidates.len() > 1 };
            let d = Decision {
                profile: p.clone(),
                source: Source::Continue,
                reason: format!("{} [{}]", hit.reason, hit.rule),
                selector_usage: None,
                selector_called: false,
                review_worth: false,
                class_rule: Some(n.required_rule),
                continuity: Some(Record {
                    outcome: Outcome::Keep,
                    rule: hit.rule.clone(),
                    switch_cost_tokens: tokens,
                    selector_saved: saved,
                }),
            };
            return Ok((d, notes));
        }
    }
    if let Some((agent, hit, _)) = &cont {
        notes.push(format!("continuity: {} {} (rule {}): {}", hit.outcome, agent_label(*agent), hit.rule, hit.reason));
    }
    notes.extend(n.notes);
    let (left, learn_notes) = match deps.learned {
        Some(l) => {
            let (ranked, mut notes) = l.rank(n.candidates);
            // within a class, the profile with the best quality for the quota it costs first
            let (ordered, rank) = l.order(ranked, &quota_left);
            notes.extend(rank);
            (ordered, notes)
        }
        None => (n.candidates, vec![]),
    };
    notes.extend(learn_notes);
    if left.is_empty() {
        return Err("no admissible configuration (see `miso profiles`)".into());
    }
    if !left.iter().any(|p| p.id == cfg.reference) {
        cfg.reference = left[0].id.clone();
    }
    let mut out = select(cfg, &left, prompt, summary, quotas, deps, &mut notes, announce, say, Some(&fx))?;
    out.0.class_rule = Some(n.required_rule);
    if let Some((agent, hit, _)) = &cont {
        // the selector may still land on the holder (everything else out): then nothing switched
        let moved = out.0.profile.agent != *agent;
        let (outcome, rule) = if moved { (hit.outcome, hit.rule.clone()) } else { (Outcome::Keep, "keep-only-option".to_string()) };
        out.0.continuity = Some(Record { outcome, rule, switch_cost_tokens: tokens, selector_saved: false });
    }
    if let Some(h) = &holder {
        if out.0.profile.agent != h.agent {
            let ctx = match input.holder_ctx {
                (Some(used), Some(win)) => format!("; {} had used {used} of {win} tokens of context", h.agent),
                (Some(used), None) => format!("; {} had used {used} tokens of context", h.agent),
                _ => String::new(),
            };
            let chars = input.handoff_chars.map_or(String::new(), |c| format!("~{c} characters of conversation handed over as an excerpt"));
            let hint = format!(
                "switch cost: {}{ctx}",
                if chars.is_empty() { "an excerpt of the conversation is handed over".to_string() } else { chars }
            );
            out.1.push(hint);
        }
    }
    Ok(out)
}

/// What the continuity rules look at: the holder, the task, the conversation.
fn continuity_ctx(
    cfg: &Config,
    candidates: &[&registry::Profile],
    quota_left: &dyn Fn(&registry::Profile) -> Option<f64>,
    pr: &Prefer,
    fx: &FusionCtx,
    deps: &Deps,
    input: &fusion::Input,
) -> continuity::Ctx {
    let h = pr.agent;
    let mine: Vec<&registry::Profile> =
        candidates.iter().copied().filter(|p| p.agent == h && (p.roles.is_empty() || p.roles.contains(&fusion::Role::Main))).collect();
    let configured = cfg.profiles.iter().any(|p| p.agent == h && p.enabled);
    let failed = !(deps.exe_ok)(h) || !configured || input.exclude.contains(&h) || deps.health.cooling(h, deps.now).is_some();
    let left = mine.first().and_then(|p| quota_left(p));
    let min = cfg.routing.switch_min_quota_pct / 100.0;
    let quota_low = !failed && (mine.is_empty() || left.is_some_and(|l| l < min));
    let last = input.holder_profile.as_deref().and_then(|id| candidates.iter().find(|p| p.id == id));
    let capable = mine.iter().any(|p| p.class >= fx.required);
    continuity::Ctx {
        holder_failed: failed,
        quota_low,
        continuation: fx.signals.continuation,
        holder_capable: capable,
        overqualified: capable && last.is_some_and(|l| l.class > fx.required),
        better_elsewhere: candidates.iter().any(|p| p.agent != h && p.class >= fx.required),
        large: input.holder_ctx.0.is_some_and(|t| t >= cfg.routing.switch_cost_tokens) && !continuity::cache_expired(h, input.holder_idle),
        native_router: input.native_router.unwrap_or_else(|| continuity::native_router(h)),
        risk: fx.signals.risk,
        scope: fx.signals.scope,
    }
}

/// The configuration a kept holder answers with, without asking the selector: the one of its
/// last message when it still does the job (never a downgrade), else the cheapest of the
/// required class (the best it has when it falls short); ties go to the reference, then to a
/// medium effort.
fn keep_profile<'a>(
    cfg: &Config,
    mine: &[&'a registry::Profile],
    required: fusion::Class,
    last: Option<&str>,
    capable: bool,
) -> Option<&'a registry::Profile> {
    let best = mine.iter().map(|p| p.class).max()?;
    let pool: Vec<&registry::Profile> =
        mine.iter().copied().filter(|p| if capable { p.class >= required } else { p.class == best }).collect();
    if let Some(l) = last.and_then(|id| pool.iter().copied().find(|p| p.id == id)) {
        return Some(l);
    }
    pool.into_iter().min_by_key(|p| (p.class, p.id != cfg.reference, p.effort.as_deref() != Some("medium")))
}

/// Enabled profiles whose CLI is installed (and allowed by the permission settings), with a
/// note for each enabled profile left out.
fn admissible<'a>(cfg: &'a Config, exe_ok: &dyn Fn(AgentKind) -> bool) -> (Vec<&'a registry::Profile>, Vec<String>) {
    let adm = registry::filter_admissible(cfg, exe_ok);
    let notes = adm.excluded.iter().filter(|(p, _)| p.enabled).map(|(p, why)| format!("excluded: {} — {why}", p.id)).collect();
    (adm.admissible.clone(), notes)
}

/// The name of an agent as shown in notes (`agy` for antigravity).
fn agent_label(k: AgentKind) -> String {
    if k == AgentKind::Antigravity {
        "agy".to_string()
    } else {
        k.to_string()
    }
}

/// Drop the agents that cannot take the turn: the ones named in `exclude` (a failed attempt
/// being retried elsewhere; an error when nobody else is left) and the ones on cooldown (kept
/// when every candidate is cooling, with a note: a possibly failing agent beats no agent).
/// Applies to every tier, eco included.
fn apply_health(
    cfg: &mut Config,
    candidates: &mut Vec<&registry::Profile>,
    notes: &mut Vec<String>,
    deps: &Deps,
    exclude: &[AgentKind],
) -> Result<(), String> {
    if !exclude.is_empty() && candidates.iter().any(|p| exclude.contains(&p.agent)) {
        let rest: Vec<&registry::Profile> = candidates.iter().copied().filter(|p| !exclude.contains(&p.agent)).collect();
        if rest.is_empty() {
            return Err(format!(
                "no other agent available: {} failed and nothing else is admissible",
                exclude.iter().map(|k| agent_label(*k)).collect::<Vec<_>>().join(", ")
            ));
        }
        for k in exclude {
            notes.push(format!("excluded: {} — it just failed on this message", agent_label(*k)));
        }
        *candidates = rest;
        if !candidates.iter().any(|p| p.id == cfg.reference) {
            cfg.reference = candidates[0].id.clone();
        }
    }
    let cooling = |p: &registry::Profile| deps.health.cooling(p.agent, deps.now);
    let (cold, rest): (Vec<&registry::Profile>, Vec<&registry::Profile>) = candidates.iter().copied().partition(|p| cooling(p).is_some());
    if cold.is_empty() {
        return Ok(());
    }
    let mut agents: Vec<AgentKind> = cold.iter().map(|p| p.agent).collect();
    agents.sort_by_key(|a| *a as u8);
    agents.dedup();
    let mut say = |tail: &str| {
        for a in &agents {
            if let Some(c) = deps.health.cooling(*a, deps.now) {
                notes.push(format!("{} cooling down {}{tail}", agent_label(*a), c.describe()));
            }
        }
    };
    if rest.is_empty() {
        say(": every candidate is cooling down, cooldowns ignored");
        return Ok(());
    }
    say("");
    *candidates = rest;
    if !candidates.iter().any(|p| p.id == cfg.reference) {
        cfg.reference = candidates[0].id.clone();
    }
    Ok(())
}

/// Read the quotas (only worth it when there is a choice to make) and drop the profiles whose
/// agent is almost out of quota, unless nothing else is left. Returns the quotas read.
fn apply_quota(
    cfg: &mut Config,
    candidates: &mut Vec<&registry::Profile>,
    notes: &mut Vec<String>,
    deps: &Deps,
    say: &dyn Fn(&str),
) -> Vec<quotas::AgentQuota> {
    if candidates.len() <= 1 {
        return vec![];
    }
    let mut agents: Vec<AgentKind> = candidates.iter().map(|p| p.agent).collect();
    if let Some(s) = cfg.selector.as_ref().filter(|s| s.provider == "cli") {
        agents.extend(s.chain.iter().map(|a| a.agent));
    }
    agents.sort_by_key(|a| *a as u8);
    agents.dedup();
    say("  reading quotas (claude /usage, agy /quota, codex journal)…");
    let quotas = (deps.gather)(cfg, &agents);
    let threshold = cfg.min_remaining_pct / 100.0;
    let low = |p: &registry::Profile| limits::for_profile(p, &quotas).filter(|q| q.min_remaining < threshold);
    let (exhausted, rest): (Vec<&registry::Profile>, Vec<&registry::Profile>) = candidates.iter().copied().partition(|p| low(p).is_some());
    if !exhausted.is_empty() && !rest.is_empty() {
        // one note per agent window, not one per profile (an agent may have many models)
        let mut grouped: Vec<(String, Vec<&str>)> = vec![];
        for p in &exhausted {
            let why = low(p).map(|q| q.text).unwrap_or_default();
            match grouped.iter_mut().find(|g| g.0 == why) {
                Some(g) => g.1.push(p.id.as_str()),
                None => grouped.push((why, vec![p.id.as_str()])),
            }
        }
        for (why, ids) in grouped {
            let who = if ids.len() > 3 { format!("{}, {} and {} more", ids[0], ids[1], ids.len() - 2) } else { ids.join(", ") };
            notes.push(format!("excluded: {who} — quota almost exhausted ({why})"));
        }
        *candidates = rest;
        if !candidates.iter().any(|p| p.id == cfg.reference) {
            // reference exhausted: the candidate with the most quota left replaces it
            let best = candidates
                .iter()
                .max_by(|a, b| {
                    let r = |p: &registry::Profile| limits::for_profile(p, &quotas).map_or(0.5, |q| q.min_remaining);
                    r(a).total_cmp(&r(b))
                })
                .expect("non-empty");
            notes.push(format!("reference {} exhausted → replaced by {} for this routing", cfg.reference, best.id));
            cfg.reference = best.id.clone();
        }
    }
    quotas
}

/// `/lock`: only this model family of the locked agent. A continuation keeps its exact
/// configuration (returned); otherwise the candidates are narrowed and the selector picks the effort.
fn apply_lock(
    cfg: &mut Config,
    candidates: &mut Vec<&registry::Profile>,
    notes: &mut Vec<String>,
    pr: &Prefer,
    model: &Option<String>,
) -> Option<Decision> {
    let label = format!(
        "{}/{}",
        if pr.agent == AgentKind::Antigravity { "agy".to_string() } else { pr.agent.to_string() },
        model.as_deref().unwrap_or("default")
    );
    let mine: Vec<&registry::Profile> = candidates.iter().copied().filter(|p| p.agent == pr.agent && &p.model == model).collect();
    if mine.is_empty() {
        notes.push(format!("lock on {label} ignored: that model is not available now (quota exhausted or disabled)"));
        return None;
    }
    if let Some(k) = pr.keep.as_ref().filter(|k| k.agent == pr.agent && &k.model == model) {
        notes.push(format!("kept {}: a continuation of the previous message (locked on {label})", k.id));
        return Some(continuation(k));
    }
    notes.push(format!("locked on {label}: the selector only picks the effort"));
    *candidates = mine;
    if !candidates.iter().any(|p| p.id == cfg.reference) {
        cfg.reference = candidates[0].id.clone();
    }
    None
}

/// Stay on the agent holding the conversation while it has enough quota. A continuation keeps
/// its exact configuration (returned); otherwise the candidates are narrowed to the agent.
fn apply_sticky(
    cfg: &mut Config,
    candidates: &mut Vec<&registry::Profile>,
    notes: &mut Vec<String>,
    pr: &Prefer,
    quotas: &[quotas::AgentQuota],
) -> Option<Decision> {
    let mine: Vec<&registry::Profile> = candidates.iter().copied().filter(|p| p.agent == pr.agent).collect();
    let left = mine.first().and_then(|p| limits::for_profile(p, quotas)).map(|q| q.min_remaining);
    let name = |k: AgentKind| if k == AgentKind::Antigravity { "agy".to_string() } else { k.to_string() };
    if !mine.is_empty() && left.is_none_or(|l| l >= pr.min_left) {
        let pct = left.map(|l| format!(", {:.0} % quota left", l * 100.0)).unwrap_or_default();
        if let Some(k) = pr.keep.as_ref().filter(|k| mine.iter().any(|p| p.id == k.id)) {
            notes.push(format!("kept {}: a continuation of the previous message{pct}", k.id));
            if let Some(q) = limits::for_profile(k, quotas) {
                notes.push(format!("quota {}: {}", k.agent, q.text));
            }
            return Some(continuation(k));
        }
        if mine.len() < candidates.len() {
            notes.push(format!("stayed on {}: its session holds the conversation{pct}", name(pr.agent)));
        }
        *candidates = mine;
        if !candidates.iter().any(|p| p.id == cfg.reference) {
            let r = pr
                .keep
                .as_ref()
                .map(|k| k.id.clone())
                .filter(|id| candidates.iter().any(|p| &p.id == id))
                .unwrap_or_else(|| candidates[0].id.clone());
            cfg.reference = r;
        }
    } else if !mine.is_empty() {
        notes.push(format!(
            "left {}: under {:.0} % quota left ({:.0} %), another agent takes over with an excerpt",
            name(pr.agent),
            pr.min_left * 100.0,
            left.unwrap_or(0.0) * 100.0
        ));
    }
    None
}

fn continuation(k: &registry::Profile) -> Decision {
    Decision {
        profile: k.clone(),
        source: Source::Continue,
        reason: "continuation of the previous message".into(),
        selector_usage: None,
        selector_called: false,
        review_worth: false,
        class_rule: None,
        continuity: None,
    }
}

/// Final choice among the remaining candidates (rules, quota dominance, selector call).
#[allow(clippy::too_many_arguments)]
fn select(
    cfg: &Config,
    candidates: &[&registry::Profile],
    prompt: &str,
    summary: &str,
    quotas: &[quotas::AgentQuota],
    deps: &Deps,
    notes: &mut Vec<String>,
    announce: bool,
    say: &dyn Fn(&str),
    fx: Option<&FusionCtx>,
) -> Result<(Decision, Vec<String>), String> {
    let quota_text = |p: &registry::Profile| limits::for_profile(p, quotas).map(|q| q.text);
    let quota_left = |p: &registry::Profile| limits::for_profile(p, quotas).map(|q| q.min_remaining);
    let used_selector = std::cell::RefCell::new(None::<String>);
    let sel = cfg.selector.clone();
    let key = sel.as_ref().filter(|s| s.provider != "cli").and_then(|s| std::env::var(&s.api_key_env).ok()).filter(|k| !k.is_empty());
    let api_impl = |sys: &str, user: &str| {
        let s = sel.as_ref().unwrap();
        *used_selector.borrow_mut() = Some(format!("API {} / {}", s.provider, s.model));
        selector::call_llm(s, key.as_deref().unwrap(), sys, user)
    };
    // CLI selectors whose executable exists and whose own quota is not exhausted
    let chain: Vec<(registry::SelectorAgent, PathBuf)> = sel
        .as_ref()
        .filter(|s| s.provider == "cli")
        .map(|s| {
            s.chain
                .iter()
                .filter_map(|a| registry::resolve_exe(cfg.cli.for_agent(a.agent)).map(|e| (a.clone(), e)))
                .filter(|(a, _)| {
                    limits::for_agent_model(a.agent, a.model.as_deref(), quotas)
                        .is_none_or(|q| q.min_remaining >= cfg.min_remaining_pct / 100.0)
                })
                .collect()
        })
        .unwrap_or_default();
    let timeout = sel.as_ref().map_or(20, |s| s.timeout_secs);
    let cli_impl = |sys: &str, user: &str| {
        let mut errs = vec![];
        for (a, exe) in &chain {
            let t = std::time::Instant::now();
            match selector::call_cli(exe, a, timeout, sys, user) {
                Ok(r) => {
                    *used_selector.borrow_mut() = Some(format!("{} ({:.1} s)", a.label(), t.elapsed().as_secs_f64()));
                    return Ok(r);
                }
                Err(e) => errs.push(format!("{}: {e}", a.label())),
            }
        }
        Err(errs.join("; "))
    };
    let llm: Option<selector::LlmFn> = if deps.llm.is_some() {
        deps.llm
    } else if !chain.is_empty() {
        Some(&cli_impl)
    } else if key.is_some() {
        Some(&api_impl)
    } else {
        None
    };
    if candidates.len() > 1 && llm.is_some() {
        say("  selecting (1 selector call)…");
    }
    let d = match fx {
        None => selector::select_auto(cfg, candidates, prompt, summary, llm, &quota_text, &quota_left)?,
        Some(fx) => {
            let p = selector::FusionPrompt { signals: fx.signals.line(), required: fx.required, exchanges: &fx.exchanges };
            selector::select_fusion(cfg, candidates, prompt, summary, llm, &quota_text, &p)?
        }
    };
    if let Some(s) = used_selector.into_inner() {
        notes.push(format!("selector: {s}"));
    } else if candidates.len() > 1 && sel.as_ref().is_some_and(|s| s.provider == "cli") && chain.is_empty() {
        notes.push("no selector CLI available (missing or quota exhausted)".into());
    }
    if let Some(q) = limits::for_profile(&d.profile, quotas) {
        notes.push(format!("quota {}: {}", d.profile.agent, q.text));
    }
    if announce {
        for n in notes.iter() {
            eprintln!("{}", Style::detect().dim(&format!("  {n}")));
        }
    }
    Ok((d, std::mem::take(notes)))
}

fn print_decision(st: &Style, d: &Decision, show: supervisor::Show) {
    emit(show, format!("{} {}  {}", st.bold("▶ Configuration:"), d.profile.label(), st.dim(&format!("[{}]", d.profile.id))));
    emit(show, format!("  Reason: {}", d.reason));
    let src = d.source.describe();
    emit(show, format!("  Source: {}", if matches!(d.source, Source::Fallback(_)) { st.yellow(&src) } else { src }));
    if let Some(u) = &d.selector_usage {
        emit(
            show,
            format!(
                "  Selector: {} tokens in / {} out, {}",
                u.input_tokens,
                u.output_tokens,
                u.cost_usd.map(|c| format!("{c:.5} USD")).unwrap_or("cost unknown".into())
            ),
        );
    }
}

/// How `miso run` reports: the agent's text as it comes (default) or one JSON object at the end.
#[derive(Clone, Default)]
struct RunOut {
    /// `--tier` was given on the command line (a configured tier alone never makes `miso run` review).
    explicit_tier: bool,
    json: bool,
    usage_file: Option<PathBuf>,
    /// The `worktree` object of the json result.
    worktree: Option<serde_json::Value>,
}

fn pass_json(role: &str, profile: &registry::Profile, o: &supervisor::Outcome) -> headless::PassJson {
    headless::PassJson {
        role: role.into(),
        profile: profile.id.clone(),
        status: o.status.to_string(),
        verdict: None,
        issues: vec![],
        usage: o.usage.clone(),
        duration_ms: o.duration_ms,
    }
}

/// `miso run`: route, run the agent (one automatic failover when it cannot have touched
/// anything), then, at the fusion tiers high and max, review what it wrote.
#[allow(clippy::too_many_arguments)]
fn run_task(
    cfg: &Config,
    cwd: &Path,
    project: &str,
    st: &Style,
    prompt: &str,
    manual: &ManualChoice,
    verbose: bool,
    outp: &RunOut,
    open_store: &dyn Fn() -> Result<Store, String>,
) -> Result<ExitCode, String> {
    use supervisor::Show;
    // with json, stdout is for the result alone: everything else goes to stderr
    let show = if outp.json { Show::Stderr } else { Show::Stdout };
    let tier = fusion::Tier::from_config(&cfg.routing);
    let fusion_tier = matches!(tier, fusion::Tier::High | fusion::Tier::Max);
    // reviewing costs quota and can put files back: only on request
    let reviewing = fusion_tier && (outp.explicit_tier || cfg.routing.headless_review);
    if fusion_tier && !reviewing {
        eprintln!("{}", Style::detect().dim("  ◆ review off in miso run (use --tier high or routing.headless_review)"));
    }
    let (decision, _) = decide(cfg, cwd, prompt, manual, true)?;
    print_decision(st, &decision, show);
    // the tree before the run: what it wrote is read from here
    let in_git = snapshot::root(cwd).is_some();
    let mut notes: Vec<String> = vec![];
    let mut snap_err: Option<String> = None;
    let start_snap = if (reviewing || outp.json) && in_git { snapshot::take(cwd).map_err(|e| snap_err = Some(e)).ok() } else { None };
    if outp.json && start_snap.is_none() {
        notes.push(match &snap_err {
            Some(e) => format!("no snapshot of the tree ({e}): changed_files is empty"),
            None => "not a git repository: changed_files is empty".into(),
        });
    }
    let new_task = |decision: &Decision| -> Result<String, String> {
        let mut store = open_store()?;
        let rec = DecisionRecord {
            source: decision.source.clone(),
            reason: decision.reason.clone(),
            selector_usage: decision.selector_usage.clone(),
            selector_called: decision.selector_called,
        };
        let task_id = store.create_task(project, decision.profile.clone(), rec);
        if let Some(t) = store.task_mut(&task_id) {
            t.tier = Some(tier.to_string());
            t.pattern = Some("single".into());
            t.kind = Some(fusion::signals::signals(prompt, 0).kind.to_string());
            t.class_rule = decision.class_rule.clone();
        }
        store.save()?;
        Ok(task_id)
    };
    let mut passes: Vec<headless::PassJson> = vec![];
    let mut task_id = new_task(&decision)?;
    let mut decision = decision;
    let store = open_store()?;
    let (_, out) = launch(cfg, store, &task_id, prompt, None, verbose, cwd, show)?;
    let mut out = out.ok_or("the run left no outcome")?;
    passes.push(pass_json("main", &decision.profile, &out));
    // one automatic failover, only when the agent cannot have touched anything
    if let Some((failed, why)) = failover_run(&out, manual.is_set()) {
        let input = fusion::Input { exclude: vec![failed], ..Default::default() };
        match decide_with(cfg, cwd, prompt, manual, true, None, tier, &input) {
            Err(e) => {
                emit(show, st.yellow(&format!("  ↻ {why}: no other agent to retry on ({e})")));
            }
            Ok((again, _)) => {
                emit(show, st.yellow(&format!("  ↻ {why}: retrying on {}", again.profile.label())));
                print_decision(st, &again, show);
                task_id = new_task(&again)?;
                decision = again;
                let store = open_store()?;
                let (_, o) = launch(cfg, store, &task_id, prompt, None, verbose, cwd, show)?;
                out = o.ok_or("the run left no outcome")?;
                passes.push(pass_json("main", &decision.profile, &out));
            }
        }
    }
    let mut team = headless::Team::default();
    let mut pattern = fusion::Pattern::Single;
    let mut driven = headless::Driven::default();
    let mut draft: Option<headless::DraftSnapshot> = None;
    if reviewing && matches!(out.status, Status::Finished | Status::Suspect) {
        match &start_snap {
            Some(start) => {
                let r = review_run(cfg, cwd, project, tier, prompt, &decision, &task_id, &out, start, verbose, show);
                (pattern, team, driven, draft) = (r.pattern, r.team, r.driven, r.draft);
                notes.extend(r.notes);
            }
            None => notes.push(match &snap_err {
                Some(e) => format!("review skipped: no snapshot of the tree before the run ({e})"),
                None => "review skipped: not a git repository, nothing to read the change from".into(),
            }),
        }
    }
    notes.extend(std::mem::take(&mut driven.notes));
    for n in &notes {
        eprintln!("{}", Style::detect().dim(&format!("  ◆ {n}")));
    }
    let interrupted = driven.interrupted || interrupt_flag().load(Ordering::SeqCst);
    let code = headless::exit_code(out.status, interrupted, driven.unresolved);
    if code == 3 {
        eprintln!("{}", st.yellow("  ◆ actionable issues remain after the review (exit code 3)"));
    }
    passes.extend(std::mem::take(&mut driven.passes));
    let changed_files = match &start_snap {
        Some(start) => snapshot::take(cwd)
            .and_then(|end| snapshot::files_between(cwd, start, &end))
            .map(|f| f.into_iter().map(|(_, p)| p).collect())
            .unwrap_or_default(),
        None => vec![],
    };
    let report = headless::RunReport {
        tier: tier.to_string(),
        pattern: pattern.to_string(),
        plan: headless::plan_json(&decision.profile, &team),
        passes,
        final_text: driven.final_text.or_else(|| out.final_text.clone()).unwrap_or_default(),
        changed_files,
        notes,
        draft_snapshot: draft,
    };
    if let Some(path) = &outp.usage_file {
        let body = serde_json::to_string_pretty(&report.usage_report()).map_err(|e| e.to_string())?;
        std::fs::write(path, body + "\n").map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    }
    if outp.json {
        let mut line = serde_json::to_string(&report).map_err(|e| e.to_string())?;
        if let Some(w) = &outp.worktree {
            // spliced in at the end, so that the order of the other fields stays
            line.pop();
            line.push_str(&format!(",\"worktree\":{w}}}"));
        }
        println!("{line}");
    }
    Ok(ExitCode::from(code))
}

struct Reviewed {
    draft: Option<headless::DraftSnapshot>,
    pattern: fusion::Pattern,
    team: headless::Team,
    driven: headless::Driven,
    notes: Vec<String>,
}

/// The review of a run that finished at a fusion tier: read the change, choose the reviewers,
/// drive the passes.
#[allow(clippy::too_many_arguments)]
fn review_run(
    cfg: &Config,
    cwd: &Path,
    project: &str,
    tier: fusion::Tier,
    prompt: &str,
    decision: &Decision,
    task_id: &str,
    out: &supervisor::Outcome,
    start: &str,
    verbose: bool,
    show: supervisor::Show,
) -> Reviewed {
    let skipped = |why: String| Reviewed {
        draft: None,
        pattern: fusion::Pattern::Single,
        team: headless::Team::default(),
        driven: headless::Driven::default(),
        notes: vec![format!("review skipped: {why}")],
    };
    // the end of the main run, taken now (nothing else wrote since: the run is over)
    let end = match snapshot::take(cwd) {
        Ok(e) => e,
        Err(e) => return skipped(format!("no snapshot of the result ({e})")),
    };
    let learned = if cfg.routing.learn { load_learned() } else { None };
    let plan = match headless::plan_review(cfg, cwd, tier, &fusion::signals::signals(prompt, 0), decision, start, &end, learned.as_ref()) {
        Ok(p) => p,
        Err(e) => return skipped(adapters::short(&e, 200)),
    };
    let roles_text = match plan.pattern {
        fusion::Pattern::Cascade => format!(
            " · judge {}, escalate {}",
            plan.team.judge.as_ref().map_or("none", |p| p.id.as_str()),
            plan.team.escalate.as_ref().map_or("none", |p| p.id.as_str())
        ),
        fusion::Pattern::Critique => {
            format!(" · critics {}", plan.team.critics.iter().map(|p| p.id.as_str()).collect::<Vec<_>>().join(", "))
        }
        fusion::Pattern::Single => String::new(),
    };
    eprintln!("{}", Style::detect().dim(&format!("  ◆ {} · {} — {}{roles_text}", tier.label(), plan.pattern, plan.reason)));
    let (rule, fallback, skipped) = (plan.rule.clone(), plan.fallback.clone(), plan.skipped_reviewers.clone());
    Store::annotate(&sessions::default_dir(), task_id, |t| {
        t.pattern_rule = Some(rule);
        t.fallback = fallback;
        t.skipped_reviewers = skipped;
    });
    if plan.pattern == fusion::Pattern::Single {
        return Reviewed { draft: None, pattern: plan.pattern, team: plan.team, driven: headless::Driven::default(), notes: vec![] };
    }
    let chain_id = sessions::new_id();
    let (pattern, cid) = (plan.pattern.to_string(), chain_id.clone());
    Store::annotate(&sessions::default_dir(), task_id, |t| {
        t.pattern = Some(pattern);
        t.chain_id = Some(cid);
    });
    let runner = headless::CliRunner {
        cfg,
        cwd,
        project,
        tier,
        pattern: plan.pattern,
        chain_id,
        kind: fusion::signals::signals(prompt, 0).kind.to_string(),
        draft_start: start.to_string(),
        draft_end: end,
        show,
        verbose,
        interrupted: interrupt_flag(),
    };
    let ctx = headless::Ctx {
        task: prompt,
        diff: &plan.diff,
        stat: &plan.stat,
        diff_chars: cfg.routing.review_diff_chars,
        limits: fusion::orchestrator::Limits { max_passes: cfg.routing.max_passes_for(tier), review_rounds: cfg.routing.review_rounds },
        parallel_critics: cfg.routing.parallel_critics,
        main_session: out.session.clone(),
    };
    let driven = headless::drive(plan.pattern, &plan.team, &decision.profile, &ctx, &runner);
    // a rejected draft was put back: say where it is and how to get it back, whatever happened since
    let draft = driven.restored.then(|| {
        let files: Vec<String> = snapshot::files_between(cwd, start, &runner.draft_end)
            .map(|f| f.into_iter().filter(|(s, _)| *s != 'D').map(|(_, p)| p).collect())
            .unwrap_or_default();
        headless::DraftSnapshot { start: start.to_string(), end: runner.draft_end.clone(), files }
    });
    if let Some(d) = &draft {
        eprintln!("{}", Style::detect().yellow(&format!("  ◆ the rejected draft was put back; {}", d.recovery_text())));
    }
    Reviewed { draft, pattern: plan.pattern, team: plan.team, driven, notes: vec![] }
}

/// The process-wide Ctrl-C flag (one handler: a failover or a review pass launches more runs).
fn interrupt_flag() -> Arc<AtomicBool> {
    static INTERRUPTED: std::sync::OnceLock<Arc<AtomicBool>> = std::sync::OnceLock::new();
    INTERRUPTED
        .get_or_init(|| {
            let flag = Arc::new(AtomicBool::new(false));
            let f = flag.clone();
            let _ = ctrlc::set_handler(move || {
                if f.swap(true, Ordering::SeqCst) {
                    // second Ctrl-C: leave immediately
                    std::process::exit(130);
                }
            });
            flag
        })
        .clone()
}

/// One line where `show` says (stdout, stderr or nowhere).
fn emit(show: supervisor::Show, line: impl std::fmt::Display) {
    match show {
        supervisor::Show::Stdout => println!("{line}"),
        supervisor::Show::Stderr => eprintln!("{line}"),
        supervisor::Show::Silent => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn launch(
    cfg: &Config,
    store: Store,
    task_id: &str,
    prompt: &str,
    resume: Option<String>,
    verbose: bool,
    cwd: &Path,
    show: supervisor::Show,
) -> Result<(ExitCode, Option<supervisor::Outcome>), String> {
    let st = Style::detect();
    // one handler for the process (a failover launches a second run): its flag is reset here
    let interrupted = interrupt_flag();
    interrupted.store(false, Ordering::SeqCst);
    let store = RefCell::new(store);
    let profile = store.borrow_mut().task_mut(task_id).ok_or("task not found")?.profile.clone();
    let adapter = adapters::for_profile(cfg, &profile);
    let exe = cfg.exe_for(&profile);
    let acp = (profile.agent == AgentKind::Acp).then(|| {
        let level = cfg.chat.permissions.clone();
        if level == "all" {
            emit(show, st.dim("  (permissions = all: this ACP agent's permission requests are approved)"));
        }
        acp_client::Params {
            name: profile.acp.clone().unwrap_or_default(),
            cwd: cwd.to_path_buf(),
            prompt: prompt.to_string(),
            images: vec![],
            model: profile.model.clone(),
            mode: profile.mode.clone(),
            level_mode: adapters::acp_level_mode(cfg, &profile, &level),
            resume: resume.clone(),
            permissions: level,
        }
    });
    let launch = adapters::Launch { exe: &exe, profile: &profile, prompt, images: &[], resume: resume.as_deref() };
    let kind = if resume.is_some() { "continue" } else { "run" };
    let started_at = sessions::now();
    let mut on_session = |id: &str| {
        let mut s = store.borrow_mut();
        if let Some(t) = s.task_mut(task_id) {
            if t.native_session_id.as_deref() != Some(id) {
                if t.native_session_id.is_some() {
                    eprintln!("  (the agent returned a new session {id})");
                }
                t.native_session_id = Some(id.to_string());
            }
        }
        let _ = s.save();
    };
    let mut on_running = || {
        let mut s = store.borrow_mut();
        if let Some(t) = s.task_mut(task_id) {
            t.status = Status::Running;
            t.updated_at = sessions::now();
        }
        let _ = s.save();
    };
    emit(show, st.dim(&format!("── {} started ({kind}) ──", profile.agent_name())));
    let out = supervisor::execute(adapter.as_ref(), &launch, cwd, verbose, &interrupted, &mut on_session, &mut on_running, acp, show);

    let mut s = store.into_inner();
    let t = s.task_mut(task_id).ok_or("task not found")?;
    t.status = out.status;
    t.updated_at = sessions::now();
    t.runs.push(RunRecord {
        kind: kind.into(),
        started_at,
        duration_ms: out.duration_ms,
        status: out.status,
        exit_code: out.exit_code,
        usage: out.usage.clone(),
        summary: out.summary.clone(),
        blockers: out.blockers.clone(),
        error: out.error.clone(),
        model: out.model.clone(),
        role: Some("main".into()),
        verdict: None,
        issues: None,
        wrote_during_review: false,
    });
    let agent_name = t.profile.agent.to_string();
    let session = t.native_session_id.clone();
    s.record_limits(&agent_name, &out.limits);
    s.save()?;

    let head = format!(
        "── Technical end: {} (code {}, {:.1} s)",
        out.status,
        out.exit_code.map(|c| c.to_string()).unwrap_or("—".into()),
        out.duration_ms as f64 / 1000.0
    );
    emit(
        show,
        match out.status {
            Status::Finished => st.green(&head),
            Status::Interrupted | Status::Suspect => st.yellow(&head),
            _ => st.red(&head),
        },
    );
    emit(show, format!("   {}", st.dim("End of the process only: this does not certify that the task was done correctly.")));
    if let Some(e) = &out.error {
        emit(show, format!("   {}", st.yellow(&format!("Detail: {e}"))));
    }
    emit(show, format!("   Usage: {}", out.usage.describe()));
    match &session {
        Some(id) => {
            emit(show, format!("   Session: {id}  →  miso continue \"…\""));
            if !out.blockers.is_empty() || out.status == Status::Interrupted {
                emit(
                    show,
                    format!("   {}", st.yellow(&format!("Interactive follow-up possible: {}", adapter.interactive_resume_hint(&exe, id)))),
                );
            }
        }
        None => emit(show, "   Session: no native session received — `miso continue` will not be possible"),
    }
    let code = match out.status {
        Status::Finished | Status::Suspect => ExitCode::SUCCESS,
        Status::Interrupted => ExitCode::from(130),
        _ => ExitCode::from(1),
    };
    Ok((code, Some(out)))
}

fn print_status(st: &Style, t: &sessions::Task, cfg: Option<&Config>) {
    println!("Project   : {}", t.project);
    println!("Task      : {}  (created {}, updated {})", t.id, sessions::fmt_ts(t.created_at), sessions::fmt_ts(t.updated_at));
    println!("Agent     : {}", t.profile.agent_name());
    println!("Config    : {}  [{}]", t.profile.label(), t.profile.id);
    println!("Choice    : {} — {}", t.decision.source.describe(), t.decision.reason);
    println!("Session   : {}", t.native_session_id.as_deref().unwrap_or("(none)"));
    let status = t.status.to_string();
    let note = if matches!(t.status, Status::Running | Status::Starting) {
        " (if no `miso` is running, the process was killed abruptly)"
    } else {
        ""
    };
    println!("Status    : {}{note}", st.bold(&status));
    match t.runs.last() {
        None => println!("Last result: none"),
        Some(r) => {
            println!(
                "Last result: {} {} — {} (code {}, {:.1} s) — {}",
                r.kind,
                sessions::fmt_ts(r.started_at),
                r.status,
                r.exit_code.map(|c| c.to_string()).unwrap_or("—".into()),
                r.duration_ms as f64 / 1000.0,
                r.usage.describe()
            );
            if let Some(e) = &r.error {
                println!("  Detail: {e}");
            }
            for b in &r.blockers {
                println!("  ✗ {b}");
            }
            if let Some(s) = &r.summary {
                println!("  Last message: {s}");
            }
        }
    }
    if let (Some(cfg), Some(id)) = (cfg, &t.native_session_id) {
        let exe = cfg.exe_for(&t.profile);
        println!("Interactive resume: {}", adapters::for_profile(cfg, &t.profile).interactive_resume_hint(&exe, id));
    }
}

/// Run a short diagnostic command with a timeout; returns (success, stdout).
fn probe(exe: &Path, args: &[&str], secs: u64) -> Option<(bool, String)> {
    let mut cmd = std::process::Command::new(exe);
    cmd.args(args);
    let o = proc::run_with_timeout(&mut cmd, None, std::time::Duration::from_secs(secs)).ok()?;
    (!o.timed_out).then(|| (o.success(), o.stdout))
}

/// The `[[acp]]` agents: executable, and what the agent says about itself (`initialize` and
/// `session/new`, no prompt, so no quota). `models`: also list the models and modes it offers.
fn acp_report(st: &Style, cfg: &Config, cwd: &Path, models: bool) {
    if cfg.acp.is_empty() {
        return;
    }
    println!("{}", st.bold(if models { "ACP agents" } else { "ACP agents (Agent Client Protocol)" }));
    let probes: Vec<_> = cfg
        .acp
        .iter()
        .map(|a| {
            let found = registry::resolve_exe(&a.command[0]);
            let handle = found.is_some().then(|| {
                let p = registry::Profile {
                    id: String::new(),
                    agent: AgentKind::Acp,
                    acp: Some(a.name.clone()),
                    mode: None,
                    model: None,
                    effort: None,
                    enabled: true,
                    strengths: vec![],
                    notes: None,
                    cost_tier: None,
                    class: crate::fusion::Class::Balanced,
                    class_defaulted: false,
                    roles: vec![],
                    extra_args: vec![],
                };
                let cmd = adapters::for_profile(cfg, &p).command(&adapters::Launch {
                    exe: &a.command[0],
                    profile: &p,
                    prompt: "",
                    images: &[],
                    resume: None,
                });
                let (cwd, name) = (cwd.to_path_buf(), a.name.clone());
                std::thread::spawn(move || acp_client::probe(cmd, &cwd, &name, std::time::Duration::from_secs(20)))
            });
            (a, found, handle)
        })
        .collect();
    for (a, found, handle) in probes {
        let label = format!("acp:{}", a.name);
        let Some(path) = found else {
            println!("  {} {label}: \"{}\" not found", st.red("✗"), a.command[0]);
            continue;
        };
        match handle.and_then(|h| h.join().ok()) {
            Some(p) if p.error.is_none() => {
                println!(
                    "  {} {label}: {} — {}{}{}",
                    st.green("✓"),
                    path.display(),
                    p.agent.as_deref().unwrap_or("agent"),
                    if p.load_session { ", resume" } else { "" },
                    if p.image { ", images" } else { "" }
                );
                if models {
                    if !p.modes.is_empty() {
                        println!("    modes: {}", p.modes.join(" "));
                    }
                    for (id, name) in &p.models {
                        println!("    {id:<32}{}", if *name == *id { String::new() } else { name.clone() });
                    }
                    if p.models.is_empty() {
                        println!("    (the agent does not list models: its default is used)");
                    }
                    println!("    use: agent = \"{label}\" in a [[profile]], model = one of the ids above");
                }
            }
            Some(p) => println!("  {} {label}: {} — {}", st.yellow("!"), path.display(), p.error.unwrap_or_default()),
            None => println!("  {} {label}: {} — did not answer", st.yellow("!"), path.display()),
        }
    }
}

/// After a `miso run` ended Failed: the agent to leave out and why, when the message can be
/// run again on another one on its own. Only for an availability failure (rate limit, login,
/// crash), only when the agent called no tool (nothing may have been changed) and only when
/// the user did not choose the agent.
fn failover_run(out: &supervisor::Outcome, manual: bool) -> Option<(AgentKind, String)> {
    let f = out.failure.as_ref()?;
    let action = fusion::failover::failover_action(f.kind, usize::from(out.tools_seen), manual, false);
    (out.status == Status::Failed && action == fusion::failover::FailoverAction::Auto)
        .then(|| (out.agent, format!("{} failed ({})", out.agent, f.kind)))
}

/// The agents currently kept out of the routing, with the moment they come back.
fn print_cooldowns(st: &Style, health: &fusion::health::Health) {
    let now = sessions::now();
    for c in health.active(now) {
        let detail = if c.detail.is_empty() { String::new() } else { format!(" — {}", adapters::short(&c.detail, 100)) };
        println!("  {}", st.yellow(&format!("Cooling down: {} {}{detail}", agent_label(c.agent), c.describe())));
    }
}

/// Does `k` answer as a logged-in CLI? Only asked of an agent held out for an auth failure.
fn auth_probe(k: AgentKind, exe: &Path) -> bool {
    match k {
        AgentKind::Claude => probe(exe, &["auth", "status"], 15).is_some_and(|(ok, out)| ok && !out.contains("\"loggedIn\": false")),
        AgentKind::Codex => probe(exe, &["login", "status"], 15).is_some_and(|(ok, _)| ok),
        AgentKind::Antigravity => probe(exe, &["models"], 30).is_some_and(|(ok, _)| ok),
        AgentKind::Acp => false,
    }
}

/// Health: an agent held out for an auth failure comes back when its login check passes; then
/// the cooldowns still running are listed.
fn doctor_health(st: &Style, cfg: &Config) {
    let mut health = fusion::health::Health::load_default();
    let now = sessions::now();
    let auth = health.agents_cooling_for(fusion::health::FailKind::Auth, now);
    if auth.is_empty() && health.active(now).is_empty() {
        return;
    }
    println!("{}", st.bold("Health"));
    for k in auth {
        let ok = registry::resolve_exe(cfg.cli.for_agent(k)).is_some_and(|exe| auth_probe(k, &exe));
        if ok {
            health.clear(k);
            println!("  {} {}: login check passed, back in the routing", st.green("✓"), agent_label(k));
        } else {
            println!("  {} {}: still not logged in (log in to the CLI, then run `miso doctor` again)", st.red("✗"), agent_label(k));
        }
    }
    if let Err(e) = health.save() {
        println!("  {}", st.yellow(&format!("cannot save health.json: {e}")));
    }
    print_cooldowns(st, &health);
}

fn doctor(st: &Style, cfg: &Config) {
    println!("{}", st.bold("Executables"));
    let mut agy_models: Option<Vec<String>> = None;
    for k in [AgentKind::Claude, AgentKind::Codex, AgentKind::Antigravity] {
        let name = cfg.cli.for_agent(k);
        match registry::resolve_exe(name) {
            None => println!("  {} {k}: \"{name}\" not found", st.red("✗")),
            Some(path) => {
                let version = if k == AgentKind::Antigravity {
                    // `agy` has no --version flag; `agy models` checks it starts and is logged in.
                    let r = probe(&path, &["models"], 30);
                    if let Some((true, out)) = &r {
                        agy_models = Some(
                            out.lines()
                                .filter_map(|l| l.split_whitespace().next())
                                .filter(|w| !w.ends_with("..."))
                                .map(String::from)
                                .collect(),
                        );
                    }
                    match r {
                        Some((true, _)) => "`agy models` OK".to_string(),
                        Some((false, _)) => "`agy models` failed (login?)".to_string(),
                        None => "`agy models` did not answer".to_string(),
                    }
                } else {
                    match probe(&path, &["--version"], 10) {
                        Some((true, out)) => out.lines().next().unwrap_or("").trim().to_string(),
                        _ => "--version failed".to_string(),
                    }
                };
                println!("  {} {k}: {} — {version}", st.green("✓"), path.display());
            }
        }
    }
    acp_report(st, cfg, &std::env::current_dir().unwrap_or_else(|_| ".".into()), false);
    doctor_health(st, cfg);
    println!("{}", st.bold(&format!("Permission levels (chat.permissions = \"{}\")", cfg.chat.permissions)));
    println!("  {:<12}{}", "", adapters::LEVELS.iter().map(|l| format!("{l:<18}")).collect::<String>());
    for k in [AgentKind::Claude, AgentKind::Codex, AgentKind::Antigravity] {
        let row: String = adapters::LEVELS
            .iter()
            .map(|l| {
                let cell = match adapters::permission_fit(k, l) {
                    adapters::Fit::Native => "native".to_string(),
                    adapters::Fit::Stricter(to) => format!("stricter ({to})"),
                    adapters::Fit::Looser(to) => format!("looser ({to})"),
                };
                format!("{cell:<18}")
            })
            .collect();
        println!("  {:<12}{row}", k.to_string());
    }
    for a in &cfg.acp {
        let p = registry::Profile {
            id: String::new(),
            agent: AgentKind::Acp,
            acp: Some(a.name.clone()),
            mode: None,
            model: None,
            effort: None,
            enabled: true,
            strengths: vec![],
            notes: None,
            cost_tier: None,
            class: crate::fusion::Class::Balanced,
            class_defaulted: false,
            roles: vec![],
            extra_args: vec![],
        };
        let row: String = adapters::LEVELS
            .iter()
            .map(|l| {
                let cell = match adapters::profile_fit(cfg, &p, l) {
                    adapters::Fit::Native => "native".to_string(),
                    adapters::Fit::Stricter(to) => format!("stricter ({to})"),
                    adapters::Fit::Looser(to) => format!("looser ({to})"),
                };
                format!("{cell:<18}")
            })
            .collect();
        println!("  {:<12}{row}", format!("acp:{}", a.name));
    }
    println!("{}", st.bold("Profile models"));
    for p in &cfg.profiles {
        let m = p.model.as_deref().unwrap_or("(CLI default)");
        let verdict = match (p.agent, &agy_models, &p.model) {
            (_, _, None) => "CLI default".to_string(),
            (AgentKind::Antigravity, Some(list), Some(m)) => {
                if list.iter().any(|x| x == m) {
                    st.green("checked (listed by `agy models`)")
                } else {
                    st.red("missing from `agy models`")
                }
            }
            _ => "availability not checked (the CLI does not list its models) — any error shows at launch".into(),
        };
        let class = if p.class_defaulted { st.yellow(&format!("{} (default)", p.class)) } else { p.class.to_string() };
        println!("  {} ({} / {m}): class {class}; {verdict}", p.id, p.agent);
    }
    let defaulted: Vec<&str> = cfg.profiles.iter().filter(|p| p.class_defaulted && p.enabled).map(|p| p.id.as_str()).collect();
    if !defaulted.is_empty() {
        println!(
            "  {} no `class` (nor `cost_tier`) for {}: treated as balanced; set class = \"fast\" | \"balanced\" | \"frontier\"",
            st.yellow("!"),
            defaulted.join(", ")
        );
    }
    println!("{}", st.bold("Selector"));
    match &cfg.selector {
        None => println!("  not configured → several candidates = reference configuration \"{}\"", cfg.reference),
        Some(s) if s.provider == "cli" => {
            for (i, a) in s.chain.iter().enumerate() {
                let ok = registry::resolve_exe(cfg.cli.for_agent(a.agent)).is_some();
                println!("  {}. CLI {} {}", i + 1, a.label(), if ok { st.green("available") } else { st.red("executable not found") });
            }
            println!("  quotas read at every routing; profile excluded under {} % left", cfg.min_remaining_pct);
        }
        Some(s) => {
            let has_key = std::env::var(&s.api_key_env).map(|v| !v.is_empty()).unwrap_or(false);
            println!(
                "  {} / {} — key ${} {}",
                s.provider,
                s.model,
                s.api_key_env,
                if has_key { st.green("present") } else { st.yellow("missing → reference used") }
            );
        }
    }
    println!("{}", st.bold("State"));
    println!("  {}", sessions::default_dir().join("tasks.json").display());
}

/// `ratatui::restore` without its `eprintln!` on failure: on a closed terminal that print
/// panics, ratatui's panic hook restores (and prints) again, and the process aborts.
pub(crate) fn restore_term() {
    let _ = ratatui::try_restore();
}

#[cfg(test)]
mod decide_tests {
    use super::*;
    use crate::quotas::{AgentQuota, QuotaRow, SourceKind, Window};

    fn cfg() -> Config {
        Config::parse(registry::tests::SAMPLE).unwrap()
    }

    fn quota(agent: &str, used: f64) -> AgentQuota {
        AgentQuota {
            agent: agent.into(),
            source: SourceKind::CodexJournal,
            observed_at: sessions::now(),
            rows: vec![QuotaRow { scope: String::new(), window: Window::Week, used: Some(used), resets_at: None, reset_text: None }],
            extra: vec![],
            error: None,
        }
    }

    fn route(cfg: &Config, prefer: Option<&Prefer>, qs: Vec<AgentQuota>) -> (Decision, Vec<String>) {
        let (exe_ok, gather) = (|_: AgentKind| true, move |_: &Config, _: &[AgentKind]| qs.clone());
        let deps = Deps { exe_ok: &exe_ok, gather: &gather, llm: None, health: &fusion::health::Health::default(), now: 0, learned: None };
        decide_auto(cfg, &std::env::temp_dir(), "do something", false, prefer, &deps, fusion::Tier::Eco).unwrap()
    }

    fn profile(cfg: &Config, id: &str) -> registry::Profile {
        cfg.profiles.iter().find(|p| p.id == id).unwrap().clone()
    }

    const NOW: u64 = 1_800_000_000;

    fn route_health(
        cfg: &Config,
        tier: fusion::Tier,
        health: &fusion::health::Health,
        exclude: Vec<AgentKind>,
    ) -> Result<(Decision, Vec<String>), String> {
        let (exe_ok, gather) = (|_: AgentKind| true, |_: &Config, _: &[AgentKind]| vec![]);
        let deps = Deps { exe_ok: &exe_ok, gather: &gather, llm: None, health, now: NOW, learned: None };
        let input = fusion::Input { exclude, ..Default::default() };
        decide_auto_in(cfg, &std::env::temp_dir(), "do something", false, None, &deps, tier, &input)
    }

    fn cooling(agents: &[(AgentKind, fusion::health::FailKind)]) -> fusion::health::Health {
        let mut h = fusion::health::Health::default();
        for (a, k) in agents {
            h.record_failure(*a, *k, Some(NOW + 3600), "test", NOW);
        }
        h
    }

    #[test]
    fn miso_run_fails_over_only_without_tool_calls_and_without_a_manual_choice() {
        use fusion::failure::Failure;
        use fusion::health::FailKind;
        let out = |kind: FailKind, tools: bool| supervisor::Outcome {
            agent: AgentKind::Codex,
            status: Status::Failed,
            exit_code: Some(1),
            duration_ms: 0,
            usage: Default::default(),
            summary: None,
            blockers: vec![],
            error: None,
            session: None,
            model: None,
            limits: vec![],
            failure: Some(Failure { kind, reset_at: None, detail: String::new() }),
            tools_seen: tools,
            final_text: None,
            tools: vec![],
        };
        assert_eq!(failover_run(&out(FailKind::RateLimit, false), false).map(|r| r.0), Some(AgentKind::Codex));
        assert!(failover_run(&out(FailKind::Crash, false), false).is_some());
        assert!(failover_run(&out(FailKind::Crash, true), false).is_none(), "a tool ran: it may have changed files");
        assert!(failover_run(&out(FailKind::Crash, false), true).is_none(), "the user chose the agent");
        assert!(failover_run(&out(FailKind::Other, false), false).is_none());
        let mut ok = out(FailKind::Crash, false);
        ok.failure = None;
        assert!(failover_run(&ok, false).is_none());
    }

    #[test]
    fn a_cooling_agent_is_excluded_in_every_tier_with_a_note() {
        use fusion::health::FailKind;
        let c = cfg();
        for tier in [fusion::Tier::Eco, fusion::Tier::Standard, fusion::Tier::Max] {
            let h = cooling(&[(AgentKind::Claude, FailKind::RateLimit)]);
            let (d, notes) = route_health(&c, tier, &h, vec![]).unwrap();
            assert_ne!(d.profile.agent, AgentKind::Claude, "{tier}");
            assert!(notes.iter().any(|n| n.starts_with("claude cooling down until ") && n.ends_with("(rate limit)")), "{notes:?}");
        }
        // an expired cooldown does not count
        let h = cooling(&[(AgentKind::Codex, FailKind::Timeout)]);
        let late = Deps { exe_ok: &|_| true, gather: &|_, _| vec![], llm: None, health: &h, now: NOW + 7200, learned: None };
        let (_, notes) =
            decide_auto_in(&c, &std::env::temp_dir(), "x", false, None, &late, fusion::Tier::Eco, &fusion::Input::default()).unwrap();
        assert!(!notes.iter().any(|n| n.contains("cooling")), "{notes:?}");
    }

    #[test]
    fn cooldowns_are_ignored_when_every_candidate_is_cooling() {
        use fusion::health::FailKind;
        let c = cfg();
        let h = cooling(&[(AgentKind::Claude, FailKind::Auth), (AgentKind::Codex, FailKind::RateLimit)]);
        let (_, notes) = route_health(&c, fusion::Tier::Eco, &h, vec![]).unwrap();
        assert!(notes.iter().any(|n| n.contains("every candidate is cooling down, cooldowns ignored")), "{notes:?}");
    }

    #[test]
    fn the_reference_follows_an_excluded_agent_without_a_selector() {
        let mut c = cfg();
        c.selector = None;
        assert!(c.profiles.iter().any(|p| p.id == c.reference && p.agent == AgentKind::Claude), "sample reference is claude");
        let h = fusion::health::Health::default();
        for tier in [fusion::Tier::Eco, fusion::Tier::Standard] {
            let (d, _) = route_health(&c, tier, &h, vec![AgentKind::Claude]).unwrap();
            assert_eq!(d.profile.agent, AgentKind::Codex, "{tier}");
        }
    }

    #[test]
    fn an_explicit_exclusion_works_without_a_cooldown_and_errors_when_nothing_is_left() {
        let c = cfg();
        let h = fusion::health::Health::default();
        let (d, notes) = route_health(&c, fusion::Tier::Eco, &h, vec![AgentKind::Claude]).unwrap();
        assert_eq!(d.profile.agent, AgentKind::Codex);
        assert!(notes.iter().any(|n| n.starts_with("excluded: claude — it just failed")), "{notes:?}");
        let err = route_health(&c, fusion::Tier::Standard, &h, vec![AgentKind::Claude, AgentKind::Codex]).unwrap_err();
        assert!(err.starts_with("no other agent available"), "{err}");
    }

    #[test]
    fn eco_and_tier_flags_override_the_config() {
        let mut c = cfg();
        apply_routing(&mut c, false, None).unwrap();
        assert_eq!(fusion::Tier::from_config(&c.routing), fusion::Tier::Standard);
        apply_routing(&mut c, true, None).unwrap();
        assert_eq!(fusion::Tier::from_config(&c.routing), fusion::Tier::Eco);
        apply_routing(&mut c, false, Some("max")).unwrap();
        assert_eq!(fusion::Tier::from_config(&c.routing), fusion::Tier::Max);
        assert!(apply_routing(&mut c, false, Some("ultra")).is_err());
    }

    #[test]
    fn manual_choice_bypasses_the_routing() {
        let c = cfg();
        let m = ManualChoice { profile: Some("codex-fast".into()), ..Default::default() };
        let (d, notes) = decide_manual(&c, &m, &|_| true).unwrap().unwrap();
        assert_eq!(d.profile.id, "codex-fast");
        assert!(notes.is_empty());
        assert!(decide_manual(&c, &ManualChoice::default(), &|_| true).is_none());
        // an explicit choice that cannot run is an error, never a silent substitution
        assert!(decide_manual(&c, &m, &|k| k != AgentKind::Codex).unwrap().is_err());
    }

    #[test]
    fn an_exhausted_agent_is_excluded_and_replaces_the_reference() {
        let c = cfg();
        let (d, notes) = route(&c, None, vec![quota("claude", 0.99), quota("codex", 0.1)]);
        assert_eq!(d.profile.id, "codex-fast");
        assert!(notes.iter().any(|n| n.starts_with("excluded: claude-main — quota almost exhausted")), "{notes:?}");
        assert!(notes.iter().any(|n| n.contains("reference claude-main exhausted → replaced by codex-fast")), "{notes:?}");
    }

    #[test]
    fn nothing_is_excluded_when_every_agent_is_low() {
        let c = cfg();
        let (_, notes) = route(&c, None, vec![quota("claude", 0.99), quota("codex", 0.99)]);
        assert!(!notes.iter().any(|n| n.starts_with("excluded")), "{notes:?}");
    }

    #[test]
    fn a_continuation_keeps_the_agent_and_its_exact_configuration() {
        let c = cfg();
        let keep = profile(&c, "codex-fast");
        let pr = Prefer { agent: AgentKind::Codex, keep: Some(keep), min_left: 0.2, lock: None };
        let (d, notes) = route(&c, Some(&pr), vec![quota("claude", 0.1), quota("codex", 0.1)]);
        assert_eq!(d.profile.id, "codex-fast");
        assert!(matches!(d.source, Source::Continue));
        assert!(!d.selector_called);
        assert!(notes.iter().any(|n| n.starts_with("kept codex-fast")), "{notes:?}");
    }

    #[test]
    fn the_sticky_agent_is_left_under_the_minimum_quota() {
        let c = cfg();
        let pr = Prefer { agent: AgentKind::Codex, keep: Some(profile(&c, "codex-fast")), min_left: 0.3, lock: None };
        // codex has 10 % left (above the exclusion threshold, below the sticky minimum)
        let (d, notes) = route(&c, Some(&pr), vec![quota("claude", 0.1), quota("codex", 0.9)]);
        assert_eq!(d.profile.id, "claude-main");
        assert!(!matches!(d.source, Source::Continue));
        assert!(notes.iter().any(|n| n.starts_with("left codex: under 30 % quota left")), "{notes:?}");
    }

    #[test]
    fn a_sticky_agent_with_enough_quota_narrows_the_candidates() {
        let c = cfg();
        let pr = Prefer { agent: AgentKind::Codex, keep: None, min_left: 0.1, lock: None };
        let (d, notes) = route(&c, Some(&pr), vec![quota("claude", 0.1), quota("codex", 0.1)]);
        assert_eq!(d.profile.agent, AgentKind::Codex);
        assert!(notes.iter().any(|n| n.starts_with("stayed on codex")), "{notes:?}");
    }
}
