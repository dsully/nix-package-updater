use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::io;
use std::num::NonZeroUsize;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitCode, Output};
use std::sync::{Arc, LazyLock};
use std::thread;

use clap::Parser;
use indicatif::HumanCount;
use itertools::Itertools;
use rayon::prelude::*;
use regex::Regex;
use rich_rust::r#box::SIMPLE;
use rich_rust::cells::cell_len;
use rich_rust::filesize::binary_with_precision;
use rich_rust::prelude::{Cell, Column, Console, JustifyMethod, Row, Rule, Status, Style, Table, Text};
use rootcause::{Result, report};
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
use strum::{EnumIter, IntoEnumIterator};

const STORE: &str = "/nix/store/";
const MAX_LABELS: usize = 3;
const DEFAULT_ROOTS: [&str; 2] = ["/run/current-system", "~/.local/state/nix/profiles/home-manager"];
// system-manager keeps no unnumbered profile link; this gcroot marks its current generation instead.
const SYSTEM_MANAGER_CURRENT: &str = "/nix/var/nix/gcroots/system-manager-current";

static DEAD: Keeper = Keeper::Dead;
static HASHED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/nix/store/[0-9a-z]{32}-").expect("valid regex"));
static GENERATION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?P<profile>.+)-\d+-link$").expect("valid regex"));
static PROCESS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:\{libproc|^/proc)/(\d+)/").expect("valid regex"));
static VERSION_SUFFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"-[^a-zA-Z].*$").expect("valid regex"));
static HOME: LazyLock<String> = LazyLock::new(|| std::env::home_dir().map_or_else(String::new, |h| h.to_string_lossy().into_owned()));

/// List the largest Nix store paths with the GC roots keeping them ('kept by', whole store only) and their direct referrers.
#[derive(Parser, Debug)]
#[command(name = "nix-top", version)]
struct Args {
    /// Limit to the closure of these paths (default: whole store).
    roots: Vec<String>,

    /// Rows to show.
    #[arg(short = 'n', long, default_value = "20")]
    count: NonZeroUsize,

    /// Rank by closure size instead of own NAR size.
    #[arg(short, long, conflicts_with = "group")]
    closure: bool,

    /// Sum NAR size per package name across versions.
    #[arg(short, long)]
    group: bool,

    /// Show full store paths instead of name and version.
    #[arg(short, long)]
    paths: bool,

    /// List every root, referrer and process (with PIDs) instead of the first few.
    #[arg(short, long)]
    verbose: bool,

    /// Show why NAME (package name or store path) is in each ROOT's closure.
    #[arg(short, long = "why", value_name = "NAME")]
    why: Option<String>,
}

/// One entry of `nix path-info --json`, or a row of the store database.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PathInfo {
    #[serde(default)]
    path: String,
    nar_size: u64,
    closure_size: Option<u64>,
    #[serde(default)]
    references: Vec<String>,
    deriver: Option<String>,
}

/// Lix/older Nix emit a list, newer Nix an object keyed by path.
#[derive(Deserialize)]
#[serde(untagged)]
enum PathInfoJson {
    List(Vec<PathInfo>),
    Keyed(BTreeMap<String, Option<PathInfo>>),
}

struct TopRow<'a> {
    size: u64,
    members: Vec<&'a str>,
    grouped: bool,
}

/// What keeps a store path alive.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Keeper {
    Dead,
    /// The current generation of a profile.
    Current(String),
    Old(String),
    Direnv(String),
    Link(String),
    /// A running process; `pid` is None once collapsed by name, or when the store censors it.
    Process {
        name: String,
        pid: Option<u32>,
    },
}

impl Keeper {
    /// Name the GC root `link` by what it is: a current or old profile generation, a process, a dev shell, or a path.
    fn from_link(link: &str, processes: &HashMap<u32, String>) -> Self {
        if let Some(pid) = process_id(link) {
            let name = processes.get(&pid).map_or("exited", String::as_str).to_owned();
            return Self::Process { name, pid: Some(pid) };
        }

        if link.starts_with('{') {
            return Self::Process {
                name: "censored".to_owned(),
                pid: None,
            };
        }

        let path = Path::new(link);
        let parts = path.components().map(Component::as_os_str).collect_vec();

        if let Some(i) = parts.iter().position(|p| *p == ".direnv") {
            return Self::Direnv(parts[i.saturating_sub(1)].to_string_lossy().into_owned());
        }

        if let Some(m) = GENERATION.captures(link) {
            let profile = PathBuf::from(&m["profile"]);
            let base = profile.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
            let name = profile_name(&base).unwrap_or(&base).to_owned();
            let pointer = if base == "system-manager" { PathBuf::from(SYSTEM_MANAGER_CURRENT) } else { profile };
            let current = pointer.is_symlink() && matches!((pointer.canonicalize(), path.canonicalize()), (Ok(a), Ok(b)) if a == b);

            return if current { Self::Current(name) } else { Self::Old(name) };
        }

        if let Some(name) = path.file_name().and_then(|n| profile_name(&n.to_string_lossy())) {
            return Self::Current(name.to_owned());
        }

        Self::Link(if HOME.is_empty() { link.to_owned() } else { link.replacen(HOME.as_str(), "~", 1) })
    }

    const fn is_process(&self) -> bool {
        matches!(self, Self::Process { .. })
    }

    /// Drop the PID so one label stands for all processes with that name.
    fn collapsed(&self) -> Self {
        match self {
            Self::Process { name, .. } => Self::Process { name: name.clone(), pid: None },
            other => other.clone(),
        }
    }

    fn sort_key(&self) -> (u8, String) {
        let rank = match self {
            Self::Dead => 0,
            Self::Current(name) if name == "system" => 1,
            Self::Current(name) if name == "home" => 2,
            Self::Current(_) | Self::Direnv(_) | Self::Link(_) => 3,
            Self::Old(_) => 4,
            Self::Process { .. } => 5,
        };

        (rank, self.to_string())
    }

    const fn legend_kind(&self) -> u8 {
        match self {
            Self::Dead => 0,
            Self::Current(_) => 1,
            Self::Old(_) => 2,
            Self::Process { .. } => 3,
            Self::Direnv(_) | Self::Link(_) => 4,
        }
    }

    fn render(&self) -> Text {
        let spec = match self {
            Self::Dead => "red",
            Self::Current(name) if name == "system" || name == "home" => "green",
            Self::Old(_) => "yellow",
            Self::Process { .. } => "blue",
            Self::Current(_) | Self::Direnv(_) | Self::Link(_) => "",
        };

        styled(&self.to_string(), spec)
    }
}

impl fmt::Display for Keeper {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Dead => f.write_str("dead"),
            Self::Current(name) | Self::Link(name) | Self::Process { name, pid: None } => f.write_str(name),
            Self::Old(name) => write!(f, "old {name}"),
            Self::Direnv(project) => write!(f, "direnv {project}"),
            Self::Process { name, pid: Some(pid) } => write!(f, "{name} {pid}"),
        }
    }
}

/// A cleanup that frees the paths only it is keeping.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter)]
enum Action {
    Dead,
    OldSystem,
    OldHome,
    OldProfile,
    Processes,
}

impl Action {
    /// The sole keeper whose paths this action frees; `Processes` frees paths only processes hold.
    fn keeper(self) -> Option<Keeper> {
        match self {
            Self::Dead => Some(Keeper::Dead),
            Self::OldSystem => Some(Keeper::Old("system".to_owned())),
            Self::OldHome => Some(Keeper::Old("home".to_owned())),
            Self::OldProfile => Some(Keeper::Old("profile".to_owned())),
            Self::Processes => None,
        }
    }

    fn freeing(keeper: &Keeper) -> Option<Self> {
        Self::iter().find(|a| a.keeper().as_ref() == Some(keeper))
    }

    fn render(self) -> Text {
        self.keeper().map_or_else(|| styled("processes", "blue"), |k| k.render())
    }

    fn command(self, holders: &[Keeper]) -> Text {
        let clean = |profile: &str| Text::new(format!("nh clean profile {profile}"));

        match self {
            Self::Dead => Text::new("nix-collect-garbage"),
            // sudo's secure_path drops the user profile holding nh.
            Self::OldSystem => Text::new(format!(
                "sudo $(command -v nh) clean profile /nix/var/nix/profiles/{}",
                if Path::new(SYSTEM_MANAGER_CURRENT).exists() {
                    "system-manager-profiles/system-manager"
                } else {
                    "system"
                }
            )),
            Self::OldHome => clean("~/.local/state/nix/profiles/home-manager"),
            Self::OldProfile => clean("~/.local/state/nix/profiles/profile"),
            Self::Processes => concat(&[
                Text::new("quit or restart "),
                capped(holders, Keeper::render, Some(MAX_LABELS)),
                Text::new(", then nix-collect-garbage"),
            ]),
        }
    }
}

struct GcState {
    roots: HashMap<Keeper, HashSet<String>>,
}

type Keepers<'a> = HashMap<&'a str, HashSet<&'a Keeper>>;

fn style(spec: &str) -> Style {
    Style::parse(spec).unwrap_or_else(|_| Style::new())
}

fn styled(text: &str, spec: &str) -> Text {
    Text::styled(text, style(spec))
}

fn concat(parts: &[Text]) -> Text {
    Text::new("").join(parts)
}

fn human(size: u64) -> String {
    binary_with_precision(size, 1)
}

fn count(n: usize) -> HumanCount {
    HumanCount(n as u64)
}

fn profile_name(name: &str) -> Option<&'static str> {
    match name {
        "current-home" | "home-manager" => Some("home"),
        "current-system" | "system-manager" | "system-manager-current" => Some("system"),
        _ => None,
    }
}

fn process_id(link: &str) -> Option<u32> {
    PROCESS.captures(link)?[1].parse().ok()
}

/// Split a store path into package name and the version/output suffix, dropping the hash.
fn split_name(path: &str) -> (String, String) {
    let name = path.strip_prefix(STORE).unwrap_or(path).split_once('-').map_or("", |(_, n)| n);
    let package = VERSION_SUFFIX.replace(name.strip_suffix(".drv").unwrap_or(name), "").into_owned();
    let rest = name[package.len()..].trim_start_matches('-').to_owned();

    (package, rest)
}

fn pname(path: &str) -> String {
    split_name(path).0
}

fn version(path: &str) -> String {
    let rest = split_name(path).1;
    let rest = rest.strip_suffix(".drv").unwrap_or(&rest);

    rest.split('-').next().unwrap_or_default().to_owned()
}

/// The store name without its version segments, so `nurl-0.4.1-fish-completions` stays distinct from `nurl-0.4.1`.
fn unversioned(path: &str) -> String {
    let (package, rest) = split_name(path);
    let rest = rest.strip_suffix(".drv").unwrap_or(&rest);

    std::iter::once(package.as_str())
        .chain(rest.split('-').filter(|s| s.starts_with(|c: char| c.is_ascii_alphabetic())))
        .join("-")
}

fn parse(json: &[u8]) -> serde_json::Result<Vec<PathInfo>> {
    Ok(match serde_json::from_slice(json)? {
        PathInfoJson::List(infos) => infos.into_iter().filter(|i| !i.path.is_empty()).collect(),
        PathInfoJson::Keyed(infos) => infos.into_iter().filter_map(|(path, info)| Some(PathInfo { path, ..info? })).collect(),
    })
}

fn expand_home(path: &str) -> String {
    path.strip_prefix('~').map_or_else(|| path.to_owned(), |rest| format!("{}{rest}", *HOME))
}

/// Index every path and list the indices it points to: its references, plus its deriver when `derivers` is set.
fn graph(infos: &[PathInfo], derivers: bool) -> (HashMap<&str, usize>, Vec<Vec<usize>>) {
    let index: HashMap<&str, usize> = infos.iter().enumerate().map(|(i, info)| (info.path.as_str(), i)).collect();
    let edges = infos
        .iter()
        .map(|i| {
            let deriver = if derivers { i.deriver.as_deref() } else { None };
            i.references.iter().map(String::as_str).chain(deriver).filter_map(|p| index.get(p).copied()).collect()
        })
        .collect();

    (index, edges)
}

/// Fill in `closure_size` the way `nix path-info -S` does: the NAR size sum over the reference closure.
fn fill_closure_sizes(infos: &mut [PathInfo]) {
    let sizes: Vec<u64> = {
        let (_, edges) = graph(infos, false);
        let nar = infos.iter().map(|i| i.nar_size).collect_vec();

        (0..infos.len())
            .into_par_iter()
            .map_init(
                || (vec![0usize; nar.len()], 0usize, Vec::new()),
                |(seen, stamp, stack), start| {
                    *stamp += 1;
                    stack.push(start);
                    let mut total = 0;

                    while let Some(i) = stack.pop() {
                        if seen[i] == *stamp {
                            continue;
                        }
                        seen[i] = *stamp;
                        total += nar[i];
                        stack.extend(edges[i].iter().filter(|&&j| seen[j] != *stamp));
                    }

                    total
                },
            )
            .collect()
    };

    for (info, size) in infos.iter_mut().zip(sizes) {
        info.closure_size = Some(size);
    }
}

/// Map each path to the GC roots whose closure holds it, or to `dead`.
fn kept_by<'a>(infos: &'a [PathInfo], gc: &'a GcState) -> Keepers<'a> {
    // shortcut: follows derivers as if keep-derivations = true and keep-outputs = false (the defaults); read `nix config show` if they change.
    let (index, edges) = graph(infos, true);

    let reached: Vec<(&Keeper, Vec<bool>)> = gc
        .roots
        .par_iter()
        .map(|(keeper, targets)| {
            let mut seen = vec![false; infos.len()];
            let mut stack = targets.iter().filter_map(|t| index.get(t.as_str()).copied()).collect_vec();

            while let Some(i) = stack.pop() {
                if std::mem::replace(&mut seen[i], true) {
                    continue;
                }
                stack.extend(edges[i].iter().filter(|&&j| !seen[j]));
            }

            (keeper, seen)
        })
        .collect();

    infos
        .iter()
        .enumerate()
        .map(|(i, info)| {
            let kept: HashSet<&Keeper> = reached.iter().filter(|(_, seen)| seen[i]).map(|(keeper, _)| *keeper).collect();
            // Matches `nix-store --gc --print-dead` under the same deriver shortcut, and saves running it.
            (info.path.as_str(), if kept.is_empty() { HashSet::from([&DEAD]) } else { kept })
        })
        .collect()
}

/// Return the `count` largest paths, or package names when `group` sums NAR size across versions.
fn top_rows(infos: &[PathInfo], count: usize, closure: bool, group: bool) -> Vec<TopRow<'_>> {
    let rows = if group {
        infos
            .iter()
            .map(|i| (pname(&i.path), i))
            .sorted_by(|a, b| a.0.cmp(&b.0))
            .chunk_by(|(name, _)| name.clone())
            .into_iter()
            .map(|(_, chunk)| {
                let members = chunk.map(|(_, i)| i).collect_vec();
                TopRow {
                    size: members.iter().map(|i| i.nar_size).sum(),
                    members: members.iter().map(|i| i.path.as_str()).collect(),
                    grouped: true,
                }
            })
            .collect_vec()
    } else {
        infos
            .iter()
            .filter_map(|i| {
                let size = if closure { i.closure_size? } else { i.nar_size };
                Some(TopRow {
                    size,
                    members: vec![i.path.as_str()],
                    grouped: false,
                })
            })
            .collect_vec()
    };

    rows.into_iter().sorted_by_key(|r| Reverse(r.size)).take(count).collect()
}

/// For each row, the sorted package names of paths that directly reference one of its members.
fn referrers(infos: &[PathInfo], rows: &[TopRow<'_>]) -> Vec<Vec<String>> {
    let wanted: HashSet<&str> = rows.iter().flat_map(|r| r.members.iter().copied()).collect();
    let mut by_ref: HashMap<&str, HashSet<&str>> = HashMap::new();

    for info in infos {
        for reference in info.references.iter().filter(|r| wanted.contains(r.as_str()) && **r != info.path) {
            by_ref.entry(reference.as_str()).or_default().insert(info.path.as_str());
        }
    }

    rows.iter()
        .map(|r| {
            r.members
                .iter()
                .filter_map(|m| by_ref.get(m))
                .flatten()
                .filter(|p| !r.members.contains(p))
                .map(|p| unversioned(p))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect()
        })
        .collect()
}

fn label(row: &TopRow<'_>, versions: &HashMap<String, HashSet<String>>, paths: bool) -> Text {
    let package = pname(row.members[0]);

    if row.grouped {
        return concat(&[styled(&package, "bold"), styled(&format!("  {} paths", row.members.len()), "dim")]);
    }

    let path = row.members[0];

    if paths {
        let (digest, name) = path.strip_prefix(STORE).unwrap_or(path).split_once('-').unwrap_or((path, ""));
        return concat(&[styled(&format!("{STORE}{digest}-"), "dim"), styled(name, "bold")]);
    }

    let others = versions.get(&unversioned(path)).map_or(0, |v| v.iter().filter(|s| !s.is_empty()).count());
    let suffix = if others > 1 { format!("  {others} versions") } else { String::new() };

    concat(&[styled(&package, "bold"), Text::new(" "), styled(&split_name(path).1, "dim"), styled(&suffix, "magenta")])
}

fn capped<T>(items: &[T], render: impl Fn(&T) -> Text, limit: Option<usize>) -> Text {
    if items.is_empty() {
        return styled("—", "dim");
    }

    let shown = items.iter().take(limit.unwrap_or(usize::MAX)).map(render).collect_vec();
    let mut text = Text::new(", ").join(&shown);

    if let Some(extra) = limit.map(|l| items.len().saturating_sub(l)).filter(|e| *e > 0) {
        text.append_styled(&format!(" +{extra}"), style("dim"));
    }

    text
}

fn run(cmd: &[&str]) -> Result<Output> {
    Ok(Command::new(cmd[0]).args(&cmd[1..]).output()?)
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).trim().to_owned()
}

/// Read every valid path and its references straight from the local store's database, which is about 8x faster than `nix path-info --all`.
fn db_path_info() -> rusqlite::Result<Vec<PathInfo>> {
    let state = std::env::var("NIX_STATE_DIR").unwrap_or_else(|_| "/nix/var/nix".to_owned());
    let db = Connection::open_with_flags(format!("{state}/db/db.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    let mut index: HashMap<i64, usize> = HashMap::new();
    let mut infos = Vec::new();

    let mut paths = db.prepare("SELECT id, path, narSize, deriver FROM ValidPaths ORDER BY path")?;
    let rows = paths.query_map([], |r| {
        let info = PathInfo {
            path: r.get(1)?,
            nar_size: r.get::<_, Option<i64>>(2)?.and_then(|n| u64::try_from(n).ok()).unwrap_or(0),
            closure_size: None,
            references: Vec::new(),
            deriver: r.get(3)?,
        };
        Ok((r.get::<_, i64>(0)?, info))
    })?;

    for row in rows {
        let (id, info) = row?;
        index.insert(id, infos.len());
        infos.push(info);
    }

    let mut refs = db.prepare("SELECT referrer, reference FROM Refs")?;

    for row in refs.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? {
        let (referrer, reference) = row?;
        if let (Some(&from), Some(&to)) = (index.get(&referrer), index.get(&reference)) {
            let path = infos[to].path.clone();
            infos[from].references.push(path);
        }
    }

    Ok(infos)
}

fn path_info<S: AsRef<str>>(roots: &[S], closure: bool) -> Result<Vec<PathInfo>> {
    let mut cmd = vec!["nix", "path-info", "--json"];

    if closure {
        cmd.push("-S");
    }
    if roots.is_empty() {
        cmd.push("--all");
    } else {
        cmd.push("-r");
        cmd.extend(roots.iter().map(AsRef::as_ref));
    }

    let output = run(&cmd)?;

    if !output.status.success() {
        return Err(report!("{}", stderr(&output)));
    }

    Ok(parse(&output.stdout)?)
}

fn process_names(pids: &BTreeSet<u32>) -> Result<HashMap<u32, String>> {
    if pids.is_empty() {
        return Ok(HashMap::new());
    }

    let output = stdout(&run(&["ps", "-o", "pid=,comm=", "-p", &pids.iter().join(",")])?);

    Ok(output
        .lines()
        .filter_map(|line| {
            let (pid, comm) = line.trim().split_once(' ').unwrap_or((line.trim(), ""));
            let base = Path::new(comm.trim()).file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
            let name = base.trim_start_matches('-').split(':').next().unwrap_or_default().to_owned();
            Some((pid.parse().ok()?, name))
        })
        .collect())
}

/// Query GC roots; None (with a warning) when the store refuses, e.g. without daemon access.
fn gc_state(err: &Console) -> Result<Option<GcState>> {
    let output = run(&["nix-store", "--gc", "--print-roots"])?;

    if !output.status.success() {
        err.print_text(&concat(&[styled("Skipping 'kept by':", "yellow"), Text::new(format!(" {}", stderr(&output)))]));
        return Ok(None);
    }

    let output = stdout(&output);
    let links = output.lines().filter_map(|line| line.rsplit_once(" -> ")).collect_vec();
    let processes = process_names(&links.iter().filter_map(|(link, _)| process_id(link)).collect())?;
    let mut roots: HashMap<Keeper, HashSet<String>> = HashMap::new();

    for (link, target) in links {
        roots.entry(Keeper::from_link(link, &processes)).or_default().insert(target.to_owned());
    }

    Ok(Some(GcState { roots }))
}

fn process_only(kept: &HashSet<&Keeper>) -> bool {
    !kept.is_empty() && kept.iter().all(|k| k.is_process())
}

/// Per action, the NAR size of paths only that action frees, plus the processes holding process-only paths, largest first.
fn reclaimable<'a>(infos: &[PathInfo], keepers: &Keepers<'a>) -> (Vec<(Action, u64)>, Vec<&'a Keeper>) {
    let mut freed: HashMap<Action, u64> = HashMap::new();
    let mut holders: HashMap<&Keeper, u64> = HashMap::new();

    for info in infos {
        let Some(kept) = keepers.get(info.path.as_str()) else { continue };

        if process_only(kept) {
            *freed.entry(Action::Processes).or_default() += info.nar_size;
            for keeper in kept {
                *holders.entry(keeper).or_default() += info.nar_size;
            }
        } else if let Ok(only) = kept.iter().exactly_one()
            && let Some(action) = Action::freeing(only)
        {
            *freed.entry(action).or_default() += info.nar_size;
        }
    }

    let freed = Action::iter().filter_map(|a| Some((a, freed.get(&a).copied().filter(|s| *s > 0)?))).collect();
    let holders = holders
        .into_iter()
        .sorted_by_cached_key(|(k, size)| (Reverse(*size), k.sort_key()))
        .map(|(k, _)| k)
        .collect();

    (freed, holders)
}

fn widest(cells: impl Iterator<Item = usize>) -> usize {
    cells.max().unwrap_or(1)
}

fn actions_grid(freed: &[(Action, u64)], holders: &[&Keeper]) -> Table {
    let holders = holders.iter().map(|h| h.collapsed()).unique().collect_vec();
    let mut grid = Table::new()
        .box_style(&SIMPLE)
        .show_header(false)
        .show_edge(false)
        .pad_edge(false)
        .padding(1, 0)
        .with_column(
            Column::new("")
                .justify(JustifyMethod::Right)
                .style(style("cyan"))
                .min_width(widest(freed.iter().map(|(_, s)| human(*s).len()))),
        )
        .with_column(Column::new("").min_width(widest(freed.iter().map(|(a, _)| a.render().cell_len()))))
        .with_column(Column::new("").style(style("bold")));

    for (action, size) in freed {
        grid.add_row(Row::new(vec![Cell::new(human(*size)), Cell::new(action.render()), Cell::new(action.command(&holders))]));
    }

    grid
}

/// Per process name: NAR size of paths held only by running processes, and the PIDs holding them.
fn process_table(infos: &[PathInfo], keepers: &Keepers<'_>) -> Table {
    let mut sizes: HashMap<&str, u64> = HashMap::new();
    let mut pids: HashMap<&str, BTreeSet<Option<u32>>> = HashMap::new();

    for info in infos {
        let Some(kept) = keepers.get(info.path.as_str()).filter(|k| process_only(k)) else {
            continue;
        };
        let mut names: HashSet<&str> = HashSet::new();

        for keeper in kept {
            if let Keeper::Process { name, pid } = keeper {
                names.insert(name);
                pids.entry(name).or_default().insert(*pid);
            }
        }

        for name in names {
            *sizes.entry(name).or_default() += info.nar_size;
        }
    }

    let rows = sizes
        .into_iter()
        .sorted_by_key(|(name, size)| (Reverse(*size), *name))
        .map(|(name, size)| {
            let held = &pids[name];
            let listed = held.iter().map(|p| p.map_or_else(|| "?".to_owned(), |p| p.to_string())).join(" ");
            [human(size), name.to_owned(), held.len().to_string(), listed]
        })
        .collect_vec();
    let width = |i: usize| widest(rows.iter().map(|r| cell_len(&r[i])));

    let mut table = Table::new()
        .box_style(&SIMPLE)
        .show_edge(false)
        .padding(1, 0)
        .with_column(Column::new("held").justify(JustifyMethod::Right).style(style("cyan")).min_width(width(0)).no_wrap())
        .with_column(Column::new("process").style(style("blue")).min_width(width(1)).no_wrap())
        .with_column(Column::new("count").justify(JustifyMethod::Right).min_width(width(2).max(5)).no_wrap())
        .with_column(Column::new("pids").style(style("dim")));

    for row in rows {
        table.add_row_cells(row);
    }

    table
}

/// Explain only the kinds of keeper that appear in `shown`.
fn legend(shown: &[Keeper]) -> Text {
    let samples = [
        (Keeper::Dead, "no GC root"),
        (Keeper::Current("system".to_owned()), "current generation"),
        (Keeper::Old("home".to_owned()), "older generation"),
        (
            Keeper::Process {
                name: "<name>".to_owned(),
                pid: None,
            },
            "running process",
        ),
        (Keeper::Link("~/link".to_owned()), "other GC root"),
    ];
    let entries = samples
        .iter()
        .filter(|(k, _)| shown.iter().any(|s| s.legend_kind() == k.legend_kind()))
        .map(|(k, d)| concat(&[k.render(), styled(&format!(" {d}"), "dim")]))
        .collect_vec();

    concat(&[styled("kept by  ", "dim"), styled("  ·  ", "dim").join(&entries)])
}

fn strip_hashes(text: &str) -> String {
    HASHED.replace_all(text, "").into_owned()
}

fn status(console: &Arc<Console>, message: &str) -> Option<Status> {
    console.is_interactive().then(|| Status::new(console, message).ok()).flatten()
}

/// Print the reverse-dependency tree from each root to every path named `name` in its closure.
fn why(name: &str, roots: &[String], console: &Arc<Console>, err: &Console) -> Result<bool> {
    let roots = if roots.is_empty() {
        DEFAULT_ROOTS.iter().map(|r| expand_home(r)).filter(|r| Path::new(r).exists()).collect()
    } else {
        roots.to_vec()
    };
    let mut found = false;

    for root in &roots {
        let targets = {
            let _status = status(console, &format!("Querying {root}…"));
            path_info(std::slice::from_ref(root), false)?
                .into_iter()
                .map(|i| i.path)
                .filter(|p| name == p || name == pname(p))
                .collect_vec()
        };

        for target in targets {
            found = true;
            let output = run(&["nix", "why-depends", "--all", root, &target])?;
            let body = if output.stdout.is_empty() { &output.stderr } else { &output.stdout };
            let title = concat(&[styled(root, "bold"), Text::new(" → "), styled(&strip_hashes(&target), "bold yellow")]);
            console.print_renderable(&Rule::with_title(title));
            console.print_text(&Text::from_ansi(&strip_hashes(&String::from_utf8_lossy(body))));
        }
    }

    if !found {
        err.print_text(&Text::new(format!("{name} is not in the closure of {}", roots.join(", "))));
    }

    Ok(found)
}

fn summary(infos: &[PathInfo], scope: &str, keepers: Option<&Keepers<'_>>) -> Text {
    let total: u64 = infos.iter().map(|i| i.nar_size).sum();
    let mut text = concat(&[styled(scope, "bold"), Text::new(format!("  {} · {} paths", human(total), count(infos.len())))]);

    if let Some(keepers) = keepers {
        let dead = infos.iter().filter(|i| keepers.get(i.path.as_str()).is_some_and(|k| k.contains(&DEAD))).collect_vec();
        let size: u64 = dead.iter().map(|i| i.nar_size).sum();
        text.append_styled(&format!(" · {} dead ({} paths)", human(size), count(dead.len())), style("red"));
    }

    text
}

/// Load the store graph, and the GC roots when looking at the whole store.
fn load(args: &Args, err: &Console) -> Result<(Vec<PathInfo>, Option<GcState>)> {
    thread::scope(|s| {
        let gc = args.roots.is_empty().then(|| s.spawn(|| gc_state(err)));

        let db = args.roots.is_empty().then(db_path_info).and_then(std::result::Result::ok).map(|mut infos| {
            if args.closure {
                fill_closure_sizes(&mut infos);
            }
            infos
        });
        let infos = db.map_or_else(|| path_info(&args.roots, args.closure), Ok);
        let gc = gc.map(|h| h.join().expect("gc_state thread panicked")).transpose();

        Ok((infos?, gc?.flatten()))
    })
}

/// The table, and the keepers its 'kept by' column shows.
fn top_table(args: &Args, infos: &[PathInfo], keepers: Option<&Keepers<'_>>) -> (Table, Vec<Keeper>) {
    let limit = (!args.verbose).then_some(MAX_LABELS);
    let mut shown = Vec::new();
    let rows = top_rows(infos, args.count.get(), args.closure, args.group);
    let names = referrers(infos, &rows);
    let versions: HashMap<String, HashSet<String>> = infos
        .iter()
        .filter(|i| Path::new(&i.path).extension().is_none_or(|e| e != "drv"))
        .map(|i| (unversioned(&i.path), version(&i.path)))
        .into_grouping_map()
        .collect();
    let scope = if args.roots.is_empty() { "Nix store".to_owned() } else { args.roots.join(" ") };

    // rich_rust ignores no_wrap when shrinking columns to fit, so pin the no_wrap columns' widths.
    let size_width = widest(rows.iter().map(|r| human(r.size).len()));
    let label_width = widest(rows.iter().map(|r| label(r, &versions, args.paths).cell_len()));

    let mut table = Table::new()
        .title(summary(infos, &scope, keepers))
        .title_justify(JustifyMethod::Left)
        .with_column(
            Column::new(if args.closure { "closure" } else { "size" })
                .justify(JustifyMethod::Right)
                .style(style("cyan"))
                .min_width(size_width)
                .no_wrap(),
        )
        .with_column(Column::new(if args.group || !args.paths { "package" } else { "path" }).min_width(label_width).no_wrap());

    if keepers.is_some() {
        table.add_column(Column::new("kept by"));
    }

    table.add_column(Column::new("used by"));

    for (row, referrer) in rows.iter().zip(&names) {
        let mut cells = vec![Cell::new(human(row.size)), Cell::new(label(row, &versions, args.paths))];

        if let Some(keepers) = keepers {
            let kept = row
                .members
                .iter()
                .filter_map(|m| keepers.get(m))
                .flatten()
                .map(|k| if args.verbose { (*k).clone() } else { k.collapsed() })
                .unique()
                .sorted_by_cached_key(Keeper::sort_key)
                .collect_vec();
            cells.push(Cell::new(capped(&kept, Keeper::render, limit)));
            shown.extend(kept.into_iter().take(limit.unwrap_or(usize::MAX)));
        }

        cells.push(Cell::new(capped(referrer, |n| Text::new(n.as_str()), limit)));
        table.add_row(Row::new(cells));
    }

    (table, shown)
}

fn main() -> Result<ExitCode> {
    let args = Args::parse();
    let console = Arc::new(Console::builder().highlight(false).build());
    let err = Console::builder().file(Box::new(io::stderr())).build();

    if let Some(name) = &args.why {
        return Ok(if why(name, &args.roots, &console, &err)? {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }

    let (infos, gc) = {
        let _status = status(&console, "Querying the Nix store…");
        load(&args, &err)?
    };
    let keepers = gc.as_ref().map(|gc| kept_by(&infos, gc));

    let (table, shown) = top_table(&args, &infos, keepers.as_ref());
    console.print_renderable(&table);

    let Some(keepers) = keepers else { return Ok(ExitCode::SUCCESS) };

    if !shown.is_empty() {
        console.print_text(&legend(&shown));
    }

    let (freed, holders) = reclaimable(&infos, &keepers);

    if !freed.is_empty() {
        console.print_text(&styled("\nFree space", "bold"));
        console.print_renderable(&actions_grid(&freed, &holders));
    }

    if args.verbose && !holders.is_empty() {
        console.print_text(&styled("\nProcesses holding store paths nothing else keeps", "bold"));
        console.print_renderable(&process_table(&infos, &keepers));
    }

    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(path: &str, nar_size: u64, refs: &[&str], deriver: Option<&str>) -> PathInfo {
        PathInfo {
            path: path.to_owned(),
            nar_size,
            closure_size: None,
            references: refs.iter().map(|r| (*r).to_owned()).collect(),
            deriver: deriver.map(str::to_owned),
        }
    }

    fn keepers<'a>(entries: &[(&'a str, &[&'a Keeper])]) -> Keepers<'a> {
        entries.iter().map(|(path, kept)| (*path, kept.iter().copied().collect())).collect()
    }

    #[test]
    fn splits_store_names() {
        assert_eq!(split_name("/nix/store/abc-python3.12-foo-1.2.3-dev"), ("python3.12-foo".to_owned(), "1.2.3-dev".to_owned()));
        assert_eq!(pname("/nix/store/abc-hello-2.12.1.drv"), "hello");
        assert_eq!(version("/nix/store/abc-hello-2.12.1.drv"), "2.12.1");
        assert_eq!(version("/nix/store/abc-source"), "");
        assert_eq!(unversioned("/nix/store/abc-nurl-0.4.1-fish-completions"), "nurl-fish-completions");
        assert_eq!(unversioned("/nix/store/abc-ipmitool-1.8.19-unstable-2025-02-18-man"), "ipmitool-unstable-man");
        assert_eq!(unversioned("/nix/store/abc-etc-100-nix-darwin.conf"), "etc-nix-darwin.conf");
        assert_eq!(unversioned("/nix/store/abc-hello-2.12.1.drv"), "hello");
    }

    #[test]
    fn formats_sizes() {
        assert_eq!(human(512), "512 bytes");
        assert_eq!(human(1536), "1.5 KiB");
        assert_eq!(count(1_234_567).to_string(), "1,234,567");
    }

    #[test]
    fn parses_list_and_keyed_path_info() {
        let list = br#"[{"path": "/nix/store/a-x", "narSize": 1, "references": ["/nix/store/a-x"]}]"#;
        let keyed = br#"{"/nix/store/a-x": {"narSize": 1, "closureSize": 3, "deriver": null}, "/nix/store/b-y": null}"#;

        let list = parse(list).expect("list");
        let keyed = parse(keyed).expect("keyed");
        assert_eq!((list.len(), list[0].path.as_str(), list[0].references.len()), (1, "/nix/store/a-x", 1));
        assert_eq!((keyed.len(), keyed[0].path.as_str(), keyed[0].closure_size), (1, "/nix/store/a-x", Some(3)));
    }

    #[test]
    fn labels_roots() {
        let processes = HashMap::from([(42, "zsh".to_owned())]);
        let zsh = Keeper::from_link("{libproc/42/maps}", &processes);

        assert_eq!(
            zsh,
            Keeper::Process {
                name: "zsh".to_owned(),
                pid: Some(42)
            }
        );
        assert_eq!(Keeper::from_link("/proc/7/maps", &processes).to_string(), "exited 7");
        assert_eq!(Keeper::from_link("{censored}", &processes).to_string(), "censored");
        assert_eq!(Keeper::from_link("/home/u/proj/.direnv/flake-profile", &processes), Keeper::Direnv("proj".to_owned()));
        assert_eq!(
            Keeper::from_link("/nix/var/nix/profiles/per-user/u/missing-3-link", &processes),
            Keeper::Old("missing".to_owned())
        );
        assert_eq!(zsh.collapsed().to_string(), "zsh");
        assert_eq!(zsh.sort_key(), (5, "zsh 42".to_owned()));
    }

    #[test]
    fn legend_lists_only_shown_kinds() {
        let shown = [Keeper::Current("home".to_owned()), Keeper::Direnv("app".to_owned())];

        assert_eq!(legend(&shown).plain(), "kept by  system current generation  ·  ~/link other GC root");
    }

    #[test]
    fn ranks_and_groups_rows() {
        let infos = [
            info("/nix/store/a-foo-1", 1, &[], None),
            info("/nix/store/b-bar-1", 5, &[], None),
            info("/nix/store/c-foo-2", 7, &[], None),
        ];

        let rows = top_rows(&infos, 1, false, true);
        assert_eq!((rows[0].size, rows[0].members.len()), (8, 2));
        assert!(top_rows(&infos, 5, true, false).is_empty());
    }

    #[test]
    fn sums_reference_closures_once() {
        let mut infos = [
            info("a", 1, &["a", "b", "c"], Some("drv")),
            info("b", 10, &["c"], Some("drv")),
            info("c", 100, &["b"], Some("drv")),
            info("drv", 1000, &[], None),
        ];

        fill_closure_sizes(&mut infos);
        let sizes = infos.iter().map(|i| i.closure_size).collect_vec();
        assert_eq!(sizes, [Some(111), Some(110), Some(110), Some(1000)]);
    }

    #[test]
    fn follows_references_and_derivers() {
        let (home, system) = (Keeper::Current("home".to_owned()), Keeper::Current("system".to_owned()));
        let infos = [
            info("a", 1, &["b", "missing"], None),
            info("b", 1, &["b"], Some("d")),
            info("c", 1, &[], None),
            info("d", 1, &[], None),
        ];
        let gc = GcState {
            roots: HashMap::from([
                (home.clone(), HashSet::from(["a".to_owned()])),
                (system.clone(), HashSet::from(["b".to_owned(), "gone".to_owned()])),
            ]),
        };

        let kept = kept_by(&infos, &gc);
        assert_eq!(kept["a"], HashSet::from([&home]));
        assert_eq!(kept["b"], HashSet::from([&home, &system]));
        assert_eq!(kept["d"], HashSet::from([&home, &system]));
        assert_eq!(kept["c"], HashSet::from([&DEAD]));
    }

    #[test]
    fn reclaims_only_what_one_keeper_holds() {
        let old_home = Keeper::Old("home".to_owned());
        let home = Keeper::Current("home".to_owned());
        let (zsh, vim) = (
            Keeper::Process {
                name: "zsh".to_owned(),
                pid: Some(1),
            },
            Keeper::Process {
                name: "vim".to_owned(),
                pid: Some(2),
            },
        );
        let infos = [
            info("dead", 1, &[], None),
            info("old", 10, &[], None),
            info("shared", 100, &[], None),
            info("procs", 1000, &[], None),
            info("vim", 5000, &[], None),
        ];
        let keepers = keepers(&[
            ("dead", &[&DEAD]),
            ("old", &[&old_home]),
            ("shared", &[&old_home, &home]),
            ("procs", &[&zsh, &vim]),
            ("vim", &[&vim]),
        ]);

        let (freed, holders) = reclaimable(&infos, &keepers);
        assert_eq!(freed, [(Action::Dead, 1), (Action::OldHome, 10), (Action::Processes, 6000)]);
        assert_eq!(holders, [&vim, &zsh]);
    }
}
