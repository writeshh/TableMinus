//! Scheduled tasks: a backup, restore or sync that runs every hour, day, week or month while the app is open. They're
//! kept in `tasks.json` in the config folder (never a synced one: they name this machine's folders and scripts).

use super::backup::{self, BackupRequest, Contents, Format, RestoreRequest, sync};
use crate::Open;
use crate::app::locations::write_safely;
use crate::connect::store::{self, PasswordMode, Saved};
use crate::error::{Error, Result};
use crate::safety::{Consent, Unlock};
use crate::sql::db::{Engine, run_shell};
use chrono::{Datelike, Days, Local, NaiveDate, NaiveDateTime, TimeDelta, Timelike};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, State};

/// How often the scheduler looks for due tasks.
const TICK: Duration = Duration::from_secs(20);
/// How late a task may start and still be on time, when it isn't to catch up.
const GRACE: TimeDelta = TimeDelta::minutes(5);
/// A script before or after a task may upload or fetch the file.
const SCRIPT_LIMIT: Duration = Duration::from_secs(3600);
/// The time in a file's name.
const STAMP: &str = "%Y-%m-%d_%H-%M-%S";
/// The endings a task gives its files.
const ENDINGS: [&str; 7] = [".sql", ".sql.gz", ".dump", ".dump.gz", ".sqlite", ".archive", ".archive.gz"];

/// When a task runs, in local time.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "every", rename_all = "lowercase", deny_unknown_fields)]
pub enum Schedule {
    Hour {
        minute: u32,
    },
    Day {
        hour: u32,
        minute: u32,
    },
    /// `day` counts from Monday, 0.
    Week {
        day: u32,
        hour: u32,
        minute: u32,
    },
    /// The last day of a month that has no such `day`.
    Month {
        day: u32,
        hour: u32,
        minute: u32,
    },
}

impl Schedule {
    fn valid(self) -> bool {
        match self {
            Schedule::Hour { minute } => minute < 60,
            Schedule::Day { hour, minute } => hour < 24 && minute < 60,
            Schedule::Week { day, hour, minute } => day < 7 && hour < 24 && minute < 60,
            Schedule::Month { day, hour, minute } => (1..=31).contains(&day) && hour < 24 && minute < 60,
        }
    }

    /// The first time after `after`; None only for a schedule that isn't valid. Times are the clock's: one that a
    /// change to summer time skips is due when the clock has passed it.
    fn next_after(self, after: NaiveDateTime) -> Option<NaiveDateTime> {
        let (hour, minute) = match self {
            Schedule::Hour { minute } => {
                let this = after.date().and_hms_opt(after.hour(), minute, 0)?;
                return Some(if this > after { this } else { this + TimeDelta::hours(1) });
            }
            Schedule::Day { hour, minute }
            | Schedule::Week { hour, minute, .. }
            | Schedule::Month { hour, minute, .. } => (hour, minute),
        };
        let falls_on = |date: NaiveDate| match self {
            Schedule::Week { day, .. } => date.weekday().num_days_from_monday() == day,
            Schedule::Month { day, .. } => {
                let last = date.checked_add_days(Days::new(1)).is_none_or(|next| next.month() != date.month());
                date.day() == day || (last && date.day() < day)
            }
            _ => true,
        };
        (0..=62)
            .filter_map(|n| after.date().checked_add_days(Days::new(n)))
            .filter(|date| falls_on(*date))
            .filter_map(|date| date.and_hms_opt(hour, minute, 0))
            .find(|at| *at > after)
    }
}

/// What a task does. The options are those of the window it was scheduled from.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum Work {
    Backup {
        connection: String,
        database: String,
        tools: Option<PathBuf>,
        contents: Contents,
        format: Format,
        gzip: bool,
        flags: String,
        folder: PathBuf,
        /// How many of its files to keep; 0 keeps all.
        keep: usize,
    },
    Restore {
        connection: String,
        database: String,
        tools: Option<PathBuf>,
        flags: String,
        path: PathBuf,
    },
    Sync {
        source: sync::Side,
        target: sync::Side,
        /// None is the whole database.
        tables: Option<Vec<String>>,
        /// Where the target is backed up first.
        folder: Option<PathBuf>,
        keep: usize,
    },
}

impl Work {
    fn connections(&self) -> Vec<&str> {
        match self {
            Work::Backup { connection, .. } | Work::Restore { connection, .. } => vec![connection],
            Work::Sync { source, target, .. } => vec![&source.connection, &target.connection],
        }
    }

    /// The connection it writes to.
    fn target(&self) -> Option<&str> {
        match self {
            Work::Backup { .. } => None,
            Work::Restore { connection, .. } => Some(connection),
            Work::Sync { target, .. } => Some(&target.connection),
        }
    }

    /// The folder its files go in, and how many to keep there.
    fn folder(&self) -> Option<(&Path, usize)> {
        match self {
            Work::Backup { folder, keep, .. } => Some((folder, *keep)),
            Work::Sync { folder, keep, .. } => folder.as_deref().map(|f| (f, *keep)),
            Work::Restore { .. } => None,
        }
    }

    fn rename(&mut self, old: &str, new: &str) {
        let names = match self {
            Work::Backup { connection, .. } | Work::Restore { connection, .. } => vec![connection],
            Work::Sync { source, target, .. } => vec![&mut source.connection, &mut target.connection],
        };
        for name in names.into_iter().filter(|n| *n == old) {
            *name = new.to_string();
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Task {
    name: String,
    enabled: bool,
    schedule: Schedule,
    /// Run late when its time passed while the app was closed or locked, rather than skip to the next.
    catch_up: bool,
    work: Work,
    /// Shell scripts. The task doesn't run when `before` fails; `after` always runs and learns the outcome.
    before: String,
    after: String,
}

/// How a run went.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Last {
    at: NaiveDateTime,
    error: Option<String>,
    file: Option<PathBuf>,
}

/// A task as the file keeps it.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Stored {
    task: Task,
    /// The next run is the schedule's first time after this: when the task was saved or last started.
    since: NaiveDateTime,
    /// The target connection's [`fingerprint`] when the user agreed to a task that writes.
    approved: Option<String>,
    last: Option<Last>,
}

#[derive(Debug, PartialEq)]
enum Due {
    No,
    Run,
    /// Its time passed too long ago, and it isn't to catch up.
    Skip,
}

impl Stored {
    fn next(&self, now: NaiveDateTime) -> Option<NaiveDateTime> {
        // `since` lies ahead only when the clock was set back.
        self.task.enabled.then(|| self.task.schedule.next_after(self.since.min(now))).flatten()
    }

    fn due(&self, now: NaiveDateTime) -> Due {
        match self.next(now) {
            Some(at) if at <= now => {
                if self.task.catch_up || now - at <= GRACE {
                    Due::Run
                } else {
                    Due::Skip
                }
            }
            _ => Due::No,
        }
    }
}

fn now() -> NaiveDateTime {
    Local::now().naive_local()
}

// ---------- The file ----------

fn file(dir: &Path) -> PathBuf {
    dir.join("tasks.json")
}

fn load(dir: &Path) -> Result<Vec<Stored>> {
    let path = file(dir);
    match std::fs::read(&path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(source) => Err(Error::File { path: path.display().to_string(), source }),
    }
}

/// Changes the file. One change at a time, as tasks finish while the user edits others.
fn update<T>(dir: &Path, change: impl FnOnce(&mut Vec<Stored>) -> Result<T>) -> Result<T> {
    static FILE: Mutex<()> = Mutex::new(());
    let _one = FILE.lock().unwrap_or_else(PoisonError::into_inner);
    let mut all = load(dir)?;
    let r = change(&mut all)?;
    write_safely(&file(dir), &serde_json::to_vec_pretty(&all)?)?;
    Ok(r)
}

fn find<'a>(all: &'a mut [Stored], name: &str) -> Result<&'a mut Stored> {
    all.iter_mut().find(|s| s.task.name == name).ok_or(Error::Invalid("the task doesn't exist any more"))
}

/// Follows a connection's new name into the tasks that use it.
pub fn rename_connection(dir: &Path, old: &str, new: &str) -> Result<()> {
    if load(dir)?.iter().all(|s| !s.task.work.connections().contains(&old)) {
        return Ok(());
    }
    update(dir, |all| {
        for s in all.iter_mut() {
            s.task.work.rename(old, new);
        }
        Ok(())
    })
}

// ---------- A task's own files ----------

/// The task's name as its files start with it.
fn slug(name: &str) -> String {
    name.trim().chars().map(|c| if c.is_alphanumeric() || " -_".contains(c) { c } else { '_' }).collect()
}

/// Deletes the task's oldest files in `folder` but for `keep`. Only a file named as the task names them counts.
fn prune(folder: &Path, name: &str, keep: usize) -> std::io::Result<()> {
    if keep == 0 {
        return Ok(());
    }
    let start = format!("{} ", slug(name));
    let mut own = vec![];
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        let file = entry.file_name();
        let Some(rest) = file.to_str().and_then(|f| f.strip_prefix(&start)) else { continue };
        let Some((stamp, ending)) = rest.split_at_checked(19) else { continue };
        if ENDINGS.contains(&ending) && entry.file_type()?.is_file() {
            own.extend(NaiveDateTime::parse_from_str(stamp, STAMP).ok().map(|at| (at, entry.path())));
        }
    }
    own.sort();
    own.iter().rev().skip(keep).try_for_each(|(_, path)| std::fs::remove_file(path))
}

// ---------- Running ----------

/// The tasks running now, by name.
#[derive(Default)]
pub struct Running(Mutex<HashSet<String>>);

impl Running {
    fn names(&self) -> MutexGuard<'_, HashSet<String>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What a target's approval stands for: another server, or a stricter level, needs the user again.
fn fingerprint(c: &Saved) -> Result<String> {
    Ok(serde_json::to_string(&(&c.url, &c.ssh, &c.options.socket, c.safety))?)
}

fn connection(all: &[Saved], name: &str) -> Result<Saved> {
    all.iter().find(|c| c.name == name).cloned().ok_or_else(|| Error::NoSuchConnection(name.to_string()))
}

/// Tells the UI to show a card for a job that a task started.
#[derive(Serialize, Clone)]
struct Started<'a> {
    id: u64,
    task: &'a str,
    file: Option<&'a Path>,
}

#[derive(Serialize, Clone)]
struct Finished<'a> {
    task: &'a str,
    /// None when the job has a card that shows the outcome.
    error: Option<&'a str>,
}

/// Starts due tasks for as long as the app runs.
pub async fn scheduler(app: AppHandle) {
    loop {
        tokio::time::sleep(TICK).await;
        // The passcode lock keeps everything from the databases; what's due waits for the unlock.
        if app.state::<Open>().unlocked().is_err() {
            continue;
        }
        let Ok(dir) = crate::dir(&app) else { continue };
        // An unreadable file shows its error in the Scheduled Tasks window.
        for stored in load(&dir).unwrap_or_default() {
            let name = stored.task.name.clone();
            match stored.due(now()) {
                Due::No => {}
                Due::Run => {
                    let app = app.clone();
                    tauri::async_runtime::spawn(async move { run(&app, &name).await });
                }
                Due::Skip => {
                    // Failing to write it means asking again at the next tick.
                    let _ = update(&dir, |all| find(all, &name).map(|s| s.since = now()));
                }
            }
        }
    }
}

/// Runs a task now, unless it's running already, and keeps the outcome with it.
async fn run(app: &AppHandle, name: &str) {
    if !app.state::<Running>().names().insert(name.to_string()) {
        return;
    }
    let mut file = None;
    let mut carded = false;
    let outcome = attempt(app, name, &mut file, &mut carded).await.err().map(|e| e.to_string());
    let last = Last { at: now(), error: outcome.clone(), file: file.filter(|f| f.is_file()) };
    if let Ok(dir) = crate::dir(app) {
        // The task may have been deleted meanwhile, and then there's nothing to note.
        let _ = update(&dir, |all| find(all, name).map(|s| s.last = Some(last)));
    }
    app.state::<Running>().names().remove(name);
    let _ = app.emit("task-done", Finished { task: name, error: outcome.as_deref().filter(|_| !carded) });
}

async fn attempt(app: &AppHandle, name: &str, file: &mut Option<PathBuf>, carded: &mut bool) -> Result<()> {
    let dir = crate::dir(app)?;
    // Noted before it runs, so a task that takes the app down doesn't start over and over.
    let stored = update(&dir, |all| {
        find(all, name).map(|s| {
            s.since = now();
            s.clone()
        })
    })?;
    let task = &stored.task;
    let connections = store::load(&dir)?;
    if let Some(target) = task.work.target()
        && stored.approved != Some(fingerprint(&connection(&connections, target)?)?)
    {
        return Err(Error::Invalid(
            "the target connection's server or safe mode changed since the task was saved. Edit the task and save it again",
        ));
    }
    if let Some((folder, _)) = task.work.folder() {
        // Not created: a missing folder is often a disk that isn't there.
        if !folder.is_dir() {
            return Err(Error::Tool(format!("The folder {} isn't there.", folder.display())));
        }
        let kind = connection(&connections, task.work.target().unwrap_or(task.work.connections()[0]))?.kind;
        *file = Some(folder.join(format!("{} {}{}", slug(name), now().format(STAMP), ending(&task.work, kind))));
    }
    if !task.before.trim().is_empty() {
        script(&task.before, name, "", file.as_deref())
            .await
            .map_err(|e| Error::Tool(format!("The script before the task {e}, so the task didn't run.")))?;
    }
    let ran = perform(app, task, file.as_deref(), carded).await;
    if ran.is_ok()
        && let Some((folder, keep)) = task.work.folder()
    {
        prune(folder, name, keep).map_err(|e| {
            *carded = false;
            Error::Tool(format!("The task ran, but its old files couldn't be deleted: {e}"))
        })?;
    }
    if !task.after.trim().is_empty() {
        let status = ran.as_ref().map_or_else(ToString::to_string, |()| String::new());
        let after = script(&task.after, name, if ran.is_ok() { "ok" } else { &status }, file.as_deref()).await;
        if let (Ok(()), Err(e)) = (&ran, after) {
            *carded = false;
            return Err(Error::Tool(format!("The task ran, but the script after it {e}.")));
        }
    }
    ran
}

/// Runs a task's script. It reads the task's name, its file and, after the task, `ok` or the error in its environment.
async fn script(code: &str, name: &str, status: &str, file: Option<&Path>) -> std::result::Result<(), String> {
    let file = file.map_or_default(|f| f.display().to_string());
    let env = [("TABLEMINUS_TASK", name), ("TABLEMINUS_STATUS", status), ("TABLEMINUS_FILE", &file)];
    run_shell(code, SCRIPT_LIMIT, &env).await.map(|_| ())
}

fn ending(work: &Work, kind: Engine) -> &'static str {
    let (custom, gzip) = match work {
        Work::Backup { format, gzip, .. } => (*format == Format::Custom, *gzip),
        // The backup ahead of a sync: pg_dump's archive, or mysqldump's script gzipped.
        _ => (true, kind != Engine::Postgres),
    };
    match (kind, gzip) {
        (Engine::Sqlite, _) => ".sqlite",
        (Engine::Mongodb, false) => ".archive",
        (Engine::Mongodb, true) => ".archive.gz",
        (Engine::Postgres, false) if custom => ".dump",
        (Engine::Postgres, true) if custom => ".dump.gz",
        (_, false) => ".sql",
        (_, true) => ".sql.gz",
    }
}

/// Starts the task's job, shows it, and waits for its end.
async fn perform(app: &AppHandle, task: &Task, file: Option<&Path>, carded: &mut bool) -> Result<()> {
    let mut ends = app.state::<backup::Jobs>().ends();
    let path = file.map(Path::to_path_buf);
    let id = match task.work.clone() {
        Work::Backup { connection, database, tools, contents, format, gzip, flags, .. } => {
            let path = path.ok_or(Error::Invalid("choose a folder for the backups"))?;
            let request = BackupRequest { database, tools, contents, format, gzip, flags, path };
            backup::start_backup(app.clone(), connection, request).await?
        }
        Work::Restore { connection, database, tools, flags, path } => {
            let request = RestoreRequest { database, create: false, tools, flags, path };
            backup::restore(app, connection, request, Consent::Given).await?
        }
        Work::Sync { source, target, tables, .. } => {
            let request = sync::SyncRequest { source, target, create: false, tables, losses: None, backup: path };
            sync::sync(app, request, Consent::Given).await?
        }
    };
    *carded = true;
    let _ = app.emit("task-started", Started { id, task: &task.name, file });
    loop {
        match ends.recv().await {
            Ok((ended, None)) if ended == id => return Ok(()),
            Ok((ended, Some(error))) if ended == id => return Err(Error::Tool(error)),
            Ok(_) => {}
            // Hundreds of jobs would have to end at once.
            Err(_) => return Err(Error::Invalid("lost track of the job")),
        }
    }
}

// ---------- Commands ----------

#[derive(Serialize)]
pub struct Shown {
    task: Task,
    next: Option<NaiveDateTime>,
    last: Option<Last>,
    running: bool,
}

#[tauri::command]
#[expect(clippy::needless_pass_by_value, reason = "Tauri hands command arguments over by value")]
pub fn tasks(app: AppHandle, open: State<'_, Open>, running: State<'_, Running>) -> Result<Vec<Shown>> {
    open.unlocked()?;
    let running = running.names().clone();
    Ok(load(&crate::dir(&app)?)?
        .into_iter()
        .map(|s| Shown { next: s.next(now()), running: running.contains(&s.task.name), last: s.last, task: s.task })
        .collect())
}

fn check(task: &Task, previous: Option<&str>, all: &[Stored]) -> Result<()> {
    if slug(&task.name).is_empty() || task.name.len() > 100 {
        return Err(Error::Invalid("name the task, in at most 100 characters"));
    }
    if !task.schedule.valid() {
        return Err(Error::Invalid("the schedule's time or day doesn't exist"));
    }
    // Two tasks whose files are named alike would delete each other's.
    let own = slug(&task.name).to_lowercase();
    if all.iter().any(|s| Some(s.task.name.as_str()) != previous && slug(&s.task.name).to_lowercase() == own) {
        return Err(Error::Invalid("another task has this name"));
    }
    if task.work.folder().is_some_and(|(f, _)| !f.is_absolute()) {
        return Err(Error::Invalid("choose a folder for the backups"));
    }
    Ok(())
}

/// Saves a new task, or `previous` as changed. Safe mode asks now for a task that writes, because nobody is there to
/// answer when it runs.
#[tauri::command]
pub async fn save_task(
    app: AppHandle,
    task: Task,
    previous: Option<String>,
    confirmed: bool,
    unlock: Option<Unlock>,
) -> Result<()> {
    app.state::<Open>().unlocked()?;
    let dir = crate::dir(&app)?;
    check(&task, previous.as_deref(), &load(&dir)?)?;
    let connections = store::load(&dir)?;
    for name in task.work.connections() {
        if connection(&connections, name)?.password_mode == PasswordMode::Ask {
            return Err(Error::Invalid(
                "a connection that asks for its password every time can't run on a schedule. Save its password first",
            ));
        }
    }
    let approved = match task.work.target() {
        Some(target) => {
            let target = connection(&connections, target)?;
            let password = if target.safety.wants_password() { store::password_for(&target).await? } else { None };
            Consent::Asked { confirmed, unlock }.check(target.safety, password.as_ref()).await?;
            Some(fingerprint(&target)?)
        }
        None => None,
    };
    update(&dir, |all| {
        check(&task, previous.as_deref(), all)?;
        let at = previous.as_ref().and_then(|p| all.iter().position(|s| s.task.name == *p));
        let last = at.and_then(|i| all[i].last.clone());
        let stored = Stored { task, since: now(), approved, last };
        match at {
            Some(i) => all[i] = stored,
            None => all.push(stored),
        }
        Ok(())
    })
}

/// Pauses or resumes a task. A resumed one waits for its next time.
#[tauri::command]
#[expect(clippy::needless_pass_by_value, reason = "Tauri hands command arguments over by value")]
pub fn enable_task(app: AppHandle, open: State<'_, Open>, name: String, enabled: bool) -> Result<()> {
    open.unlocked()?;
    update(&crate::dir(&app)?, |all| find(all, &name).map(|s| (s.task.enabled, s.since) = (enabled, now())))
}

/// Deletes a task; its files stay.
#[tauri::command]
#[expect(clippy::needless_pass_by_value, reason = "Tauri hands command arguments over by value")]
pub fn delete_task(app: AppHandle, open: State<'_, Open>, name: String) -> Result<()> {
    open.unlocked()?;
    update(&crate::dir(&app)?, |all| {
        all.retain(|s| s.task.name != name);
        Ok(())
    })
}

/// Runs a task now, whatever its schedule says. The outcome arrives as events.
#[tauri::command]
pub async fn run_task(app: AppHandle, name: String) -> Result<()> {
    app.state::<Open>().unlocked()?;
    tauri::async_runtime::spawn(async move { run(&app, &name).await });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M").unwrap()
    }

    fn stored(schedule: Schedule, since: &str, catch_up: bool) -> Stored {
        let work = Work::Restore {
            connection: "a".into(),
            database: "d".into(),
            tools: None,
            flags: String::new(),
            path: "/f".into(),
        };
        let task = Task {
            name: "t".into(),
            enabled: true,
            schedule,
            catch_up,
            work,
            before: String::new(),
            after: String::new(),
        };
        Stored { task, since: at(since), approved: None, last: None }
    }

    #[test]
    fn next_after_should_find_the_next_time_of_each_schedule() {
        let day = Schedule::Day { hour: 2, minute: 30 };
        let week = Schedule::Week { day: 0, hour: 9, minute: 0 };
        let month = Schedule::Month { day: 31, hour: 0, minute: 0 };
        for (schedule, after, next) in [
            (Schedule::Hour { minute: 15 }, "2026-12-31 23:15", "2027-01-01 00:15"),
            (Schedule::Hour { minute: 15 }, "2026-12-31 23:14", "2026-12-31 23:15"),
            (day, "2026-12-22 02:29", "2026-12-22 02:30"),
            (day, "2026-12-22 02:30", "2026-12-23 02:30"),
            (week, "2026-12-22 10:00", "2026-12-28 09:00"),
            (week, "2026-12-28 09:00", "2027-01-04 09:00"),
            (month, "2027-01-31 00:00", "2027-02-28 00:00"),
            (month, "2028-02-01 12:00", "2028-02-29 00:00"),
            (month, "2027-02-28 00:00", "2027-03-31 00:00"),
        ] {
            assert_eq!(schedule.next_after(at(after)), Some(at(next)), "{schedule:?} after {after}");
        }
        assert!(
            !Schedule::Day { hour: 24, minute: 0 }.valid() && !Schedule::Month { day: 0, hour: 0, minute: 0 }.valid()
        );
    }

    #[test]
    fn due_should_run_a_missed_time_once_or_skip_it() {
        let daily = Schedule::Day { hour: 2, minute: 0 };
        let mut s = stored(daily, "2026-12-01 03:00", true);
        assert_eq!(s.due(at("2026-12-02 01:59")), Due::No);
        assert_eq!(s.due(at("2026-12-09 12:00")), Due::Run);
        s.since = at("2026-12-09 12:00"); // as a run notes
        assert_eq!(s.due(at("2026-12-09 12:01")), Due::No, "one run for all that was missed");
        let s = stored(daily, "2026-12-01 03:00", false);
        assert_eq!(s.due(at("2026-12-02 02:04")), Due::Run);
        assert_eq!(s.due(at("2026-12-02 08:00")), Due::Skip);
        let mut s = stored(daily, "2027-06-01 00:00", true);
        assert_eq!(s.next(at("2026-12-02 01:00")), Some(at("2026-12-02 02:00")), "the clock was set back");
        s.task.enabled = false;
        assert_eq!(s.due(at("2028-01-01 00:00")), Due::No);
    }

    #[test]
    fn prune_should_delete_only_the_tasks_own_oldest_files() {
        let dir = std::env::temp_dir().join(format!("tableminus-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("shop_1 2020-01-01_00-00-00.dump")).unwrap(); // a folder
        let others = [
            "shop_1 old.dump",
            "shop_1 2020-01-01_00-00-00.txt",
            "shop_1 2020-01-01_00-00-00.dump.part",
            "shop_1 b 2020-01-01_00-00-00.dump",
            "shop 2020-01-01_00-00-00.dump",
            "shop_1 2020-01-01_00-00-00é.dump",
        ];
        let own = ["2026-01-01_00-00-00.sql", "2026-01-02_00-00-00.dump", "2026-01-03_00-00-00.sql.gz"];
        let own = own.map(|f| format!("shop_1 {f}"));
        for f in others.iter().copied().chain(own.iter().map(String::as_str)) {
            std::fs::write(dir.join(f), "x").unwrap();
        }
        prune(&dir, "shop/1", 0).unwrap();
        assert!(dir.join(&own[0]).exists(), "0 keeps all");
        prune(&dir, "shop/1", 2).unwrap();
        assert_eq!(own.map(|f| dir.join(f).exists()), [false, true, true]);
        assert!(others.iter().all(|f| dir.join(f).exists()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tasks_should_survive_the_file_and_follow_a_renamed_connection() {
        let dir = std::env::temp_dir().join(format!("tableminus-tasks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(load(&dir).unwrap().is_empty());
        let s = stored(Schedule::Month { day: 1, hour: 5, minute: 0 }, "2026-12-01 03:00", true);
        update(&dir, |all| {
            all.push(s.clone());
            Ok(())
        })
        .unwrap();
        rename_connection(&dir, "a", "b").unwrap();
        let back = load(&dir).unwrap().remove(0);
        assert_eq!((back.task.work.connections(), back.task.schedule), (vec!["b"], s.task.schedule));
        assert!(check(&Task { name: "T".into(), ..s.task.clone() }, None, std::slice::from_ref(&back)).is_err());
        assert!(check(&s.task, Some("t"), &[back]).is_ok(), "itself");
        std::fs::write(file(&dir), "{").unwrap();
        assert!(update(&dir, |_| Ok(())).is_err() && std::fs::read(file(&dir)).unwrap() == b"{", "never overwritten");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
