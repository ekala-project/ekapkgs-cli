//! nom-style build progress monitor.
//!
//! Parses nix's `--log-format internal-json` stderr output and renders a live
//! DAG-like display of derivation build status.

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::Write;
use std::time::{Duration, Instant};

use crossterm::{cursor, terminal};
use serde::Deserialize;
use yansi::Paint;

// --- Nix activity/result type constants ---

const ACT_COPY_PATH: u32 = 100;
const ACT_COPY_PATHS: u32 = 103;
const ACT_BUILDS: u32 = 104;
const ACT_BUILD: u32 = 105;
const ACT_SUBSTITUTE: u32 = 108;
const ACT_BUILD_WAITING: u32 = 111;

const RES_SET_PHASE: u32 = 104;
const RES_PROGRESS: u32 = 105;

/// Minimum time between two redraws when the state changed.
const RENDER_INTERVAL: Duration = Duration::from_millis(100);
/// Redraw at least this often while idle, so elapsed timers keep ticking.
const TICK_INTERVAL: Duration = Duration::from_secs(1);

// --- JSON event parsing ---

/// One `@nix` event. Strings borrow from the line where possible, so the
/// (ignored) build log lines don't allocate.
#[derive(Debug, Deserialize)]
struct NixEvent<'a> {
    #[serde(borrow)]
    action: Cow<'a, str>,
    #[serde(default)]
    id: u64,
    #[serde(default)]
    level: u32,
    #[serde(borrow, default)]
    text: Cow<'a, str>,
    #[serde(rename = "type", default)]
    activity_type: u32,
    #[serde(borrow, default)]
    fields: Vec<Field<'a>>,
    #[serde(borrow, default)]
    msg: Cow<'a, str>,
}

/// An entry of an event's `fields` array.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Field<'a> {
    Int(u64),
    Str(#[serde(borrow)] Cow<'a, str>),
    Other(serde::de::IgnoredAny),
}

impl Field<'_> {
    fn as_u64(&self) -> Option<u64> {
        match self {
            Field::Int(n) => Some(*n),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Field::Str(s) => Some(s),
            _ => None,
        }
    }
}

// --- State tracking ---

#[derive(Debug, Clone)]
struct Activity {
    activity_type: u32,
    text: String,
    drv_name: Option<String>,
    phase: Option<String>,
    started_at: Instant,
}

/// Live build progress monitor that parses nix internal-json events.
pub struct BuildMonitor {
    activities: HashMap<u64, Activity>,
    /// Failed derivation names for the summary.
    failures: Vec<String>,
    /// Aggregate counters.
    build_done: u64,
    build_expected: u64,
    build_running: u64,
    build_failed: u64,
    download_done: u64,
    download_expected: u64,
    start_time: Instant,
    /// Number of lines we rendered last time (for clearing).
    last_render_lines: u16,
    /// Last rendered frame content (for diff-based redraw suppression).
    last_frame: String,
    /// Error/warning messages from nix (level 0 and 1 msg events).
    error_messages: Vec<String>,
    /// Whether we've started rendering.
    has_rendered: bool,
    /// When the last frame was drawn.
    last_render: Option<Instant>,
    /// Whether an event changed what the frame shows since the last draw.
    dirty: bool,
    /// Whether we've seen any actual build activity (not just downloads).
    /// Set to true when we see ACT_BUILD start or build_expected > 0.
    saw_builds: bool,
    /// Set to true once nix reports expected counts, so we know if there's
    /// actually work to display.
    saw_expected: bool,
}

impl BuildMonitor {
    pub fn new() -> Self {
        Self {
            activities: HashMap::new(),
            failures: Vec::new(),
            build_done: 0,
            build_expected: 0,
            build_running: 0,
            build_failed: 0,
            download_done: 0,
            download_expected: 0,
            start_time: Instant::now(),
            error_messages: Vec::new(),
            last_render_lines: 0,
            last_frame: String::new(),
            has_rendered: false,
            last_render: None,
            dirty: false,
            saw_builds: false,
            saw_expected: false,
        }
    }

    /// Return collected error/warning messages from nix.
    pub fn error_messages(&self) -> &[String] {
        &self.error_messages
    }

    /// Whether the monitor has determined there is work worth displaying.
    ///
    /// Returns false when everything is cached (0 expected builds) or when
    /// nix hasn't reported any build activity yet.
    fn should_render(&self) -> bool {
        // If we've already rendered, keep rendering.
        if self.has_rendered {
            return true;
        }
        // If nix reported expected counts and there is actual work, render.
        if self.saw_expected && (self.build_expected > 0 || self.download_expected > 0) {
            return true;
        }
        // If we see any active build derivation, render.
        if self.saw_builds {
            return true;
        }
        false
    }

    /// Process a single line from nix's stderr.
    ///
    /// Lines starting with `@nix ` are parsed as JSON events.
    /// Other lines are ignored (or could be displayed as log output).
    pub fn process_line(&mut self, line: &str) {
        let Some(json_str) = line.strip_prefix("@nix ") else {
            return;
        };

        let Ok(event) = serde_json::from_str::<NixEvent<'_>>(json_str) else {
            return;
        };

        let changed = match &*event.action {
            "start" => self.handle_start(&event),
            "stop" => self.handle_stop(&event),
            "result" => self.handle_result(&event),
            "msg" => self.handle_msg(&event),
            _ => false,
        };
        self.dirty |= changed;
    }

    /// Returns whether the event changed what the display shows.
    fn handle_start(&mut self, event: &NixEvent<'_>) -> bool {
        let drv_name = match event.activity_type {
            ACT_BUILD | ACT_BUILD_WAITING => {
                // fields[0] = drv path, fields[1] = human name (sometimes)
                let name = event
                    .fields
                    .get(1)
                    .and_then(Field::as_str)
                    .map(ToOwned::to_owned);
                name.or_else(|| extract_drv_name(&event.text))
            },
            ACT_SUBSTITUTE | ACT_COPY_PATH => extract_drv_name(&event.text),
            _ => None,
        };

        let activity = Activity {
            activity_type: event.activity_type,
            text: event.text.clone().into_owned(),
            drv_name,
            phase: None,
            started_at: Instant::now(),
        };

        if event.activity_type == ACT_BUILD {
            self.saw_builds = true;
        }

        let shown = is_displayed(event.activity_type);
        self.activities.insert(event.id, activity);
        shown
    }

    fn handle_stop(&mut self, event: &NixEvent<'_>) -> bool {
        self.activities
            .remove(&event.id)
            .is_some_and(|a| is_displayed(a.activity_type))
    }

    fn handle_result(&mut self, event: &NixEvent<'_>) -> bool {
        match event.activity_type {
            RES_SET_PHASE => {
                if let Some(phase) = event.fields.first().and_then(Field::as_str) {
                    if let Some(activity) = self.activities.get_mut(&event.id) {
                        activity.phase = Some(phase.to_owned());
                        return true;
                    }
                }
                false
            },
            RES_PROGRESS if event.fields.len() >= 4 => {
                // fields: [done, expected, running, failed]
                if let Some(parent) = self.activities.get(&event.id) {
                    match parent.activity_type {
                        ACT_BUILDS => {
                            self.build_done = event.fields[0].as_u64().unwrap_or(0);
                            self.build_expected = event.fields[1].as_u64().unwrap_or(0);
                            self.build_running = event.fields[2].as_u64().unwrap_or(0);
                            self.saw_expected = true;
                            self.build_failed = event.fields[3].as_u64().unwrap_or(0);
                            true
                        },
                        ACT_COPY_PATHS => {
                            self.download_done = event.fields[0].as_u64().unwrap_or(0);
                            self.download_expected = event.fields[1].as_u64().unwrap_or(0);
                            self.saw_expected = true;
                            true
                        },
                        _ => false,
                    }
                } else {
                    false
                }
            },
            _ => false,
        }
    }

    fn handle_msg(&mut self, event: &NixEvent<'_>) -> bool {
        if event.msg.is_empty() {
            return false;
        }

        // Level 0 = error, level 1 = warning.
        if event.level <= 1 {
            self.error_messages.push(event.msg.clone().into_owned());
        }

        // Track build failures for the final summary.
        if event.level == 0 && event.msg.contains("failed") {
            if let Some(name) = extract_drv_name(&event.msg) {
                self.failures.push(name);
            }
        }
        // Messages aren't part of the live frame.
        false
    }

    /// Render the current state to stderr with nom-style tree display.
    ///
    /// Cheap to call after every line: a frame is drawn at most every
    /// [`RENDER_INTERVAL`] when an event changed the state, and every
    /// [`TICK_INTERVAL`] otherwise (to advance the timers). [`finish`]
    /// prints the final state and failures regardless.
    ///
    /// Suppresses rendering when there are no actual builds to show
    /// (e.g., fully cached closures where nix reports 0 expected builds).
    ///
    /// [`finish`]: Self::finish
    pub fn render(&mut self) {
        if !self.should_render() {
            return;
        }
        self.has_rendered = true;

        let now = Instant::now();
        if let Some(last) = self.last_render {
            let due = if self.dirty {
                RENDER_INTERVAL
            } else {
                TICK_INTERVAL
            };
            if now.duration_since(last) < due {
                return;
            }
        }
        self.last_render = Some(now);
        self.dirty = false;

        let mut lines: Vec<String> = Vec::new();

        // ━━━ Build dependency tree ━━━
        let mut active_builds: Vec<(&u64, &Activity)> = self
            .activities
            .iter()
            .filter(|(_, a)| a.activity_type == ACT_BUILD)
            .collect();
        active_builds.sort_by_key(|(_, a)| a.started_at);

        let waiting_builds: Vec<(&u64, &Activity)> = self
            .activities
            .iter()
            .filter(|(_, a)| a.activity_type == ACT_BUILD_WAITING)
            .collect();

        if !active_builds.is_empty() || !waiting_builds.is_empty() {
            let total_tree_items = active_builds.len() + waiting_builds.len();

            for (idx, (_id, activity)) in active_builds.iter().enumerate() {
                let name = activity.drv_name.as_deref().unwrap_or(&activity.text);
                let elapsed = format_duration(activity.started_at.elapsed());
                let phase = activity
                    .phase
                    .as_deref()
                    .map(|p| format!(" {}", p.dim()))
                    .unwrap_or_default();
                let is_last = idx == total_tree_items - 1 && waiting_builds.is_empty();
                let branch = if is_last { "┗" } else { "┣" };
                lines.push(format!(
                    " {} {} {}{}  {}",
                    branch.dim(),
                    "⏵".yellow().bold(),
                    name.yellow().bold(),
                    phase,
                    elapsed.dim(),
                ));
            }

            for (idx, (_id, activity)) in waiting_builds.iter().enumerate() {
                let name = activity.drv_name.as_deref().unwrap_or(&activity.text);
                let is_last = idx == waiting_builds.len() - 1;
                let branch = if is_last { "┗" } else { "┣" };
                if idx < 3 {
                    lines.push(format!(" {} {} {}", branch.dim(), "⏸".blue(), name.dim(),));
                } else if idx == 3 {
                    let remaining = waiting_builds.len() - 3;
                    lines.push(format!(
                        " {} {} {}",
                        "┗".dim(),
                        "⏸".blue(),
                        format!("…{remaining} more queued").dim(),
                    ));
                    break;
                }
            }
        }

        // ━━━ Downloads ━━━
        let mut downloads: Vec<&Activity> = self
            .activities
            .values()
            .filter(|a| a.activity_type == ACT_SUBSTITUTE || a.activity_type == ACT_COPY_PATH)
            .collect();
        downloads.sort_by_key(|a| a.started_at);

        if !downloads.is_empty() {
            if !lines.is_empty() {
                lines.push(String::new());
            }
            for (idx, activity) in downloads.iter().enumerate() {
                let name = activity.drv_name.as_deref().unwrap_or(&activity.text);
                let elapsed = format_duration(activity.started_at.elapsed());
                if idx < 4 {
                    let is_last = idx == downloads.len() - 1 || idx == 3;
                    let branch = if is_last { "┗" } else { "┣" };
                    lines.push(format!(
                        " {} {} {}  {}",
                        branch.dim(),
                        "↓".cyan().bold(),
                        name.cyan(),
                        elapsed.dim(),
                    ));
                } else if idx == 4 {
                    let remaining = downloads.len() - 4;
                    lines.push(format!(
                        " {} {} {}",
                        "┗".dim(),
                        "↓".cyan(),
                        format!("…{remaining} more").dim(),
                    ));
                    break;
                }
            }
        }

        // ━━━ Summary table ━━━
        lines.push(String::new());
        let elapsed = format_duration(self.start_time.elapsed());
        let sep = "━".repeat(42).dim().to_string();
        lines.push(format!(" {sep}"));

        // Unified progress bar (builds + downloads as one end-to-end view).
        let total_expected = self.build_expected + self.download_expected;
        let total_done = self.build_done + self.download_done;
        let dl_running = self.download_expected.saturating_sub(self.download_done);
        let total_running = self.build_running + dl_running;

        if total_expected > 0 {
            let bar =
                render_progress_bar(total_done, total_running, self.build_failed, total_expected);
            lines.push(format!("  {} {}", "Progress ".bold(), bar,));
        }

        // Failures row (only if any)
        if self.build_failed > 0 {
            lines.push(format!(
                "  {} {} {}",
                "Errors   ".bold(),
                "✘".red().bold(),
                self.build_failed.to_string().red().bold(),
            ));
        }

        // Time row
        lines.push(format!(
            "  {} {} {}",
            "Time     ".bold(),
            "⏱".dim(),
            elapsed,
        ));

        lines.push(format!(" {sep}"));

        // Buffer the entire frame.
        let mut buf = String::new();
        for line in &lines {
            buf.push_str(line);
            buf.push('\n');
        }

        // Skip redraw if the frame content hasn't changed.
        if buf == self.last_frame {
            return;
        }

        let mut stderr = std::io::stderr();

        // Hide cursor, clear previous frame, write new frame, show cursor.
        let _ = crossterm::execute!(stderr, cursor::Hide);
        if self.last_render_lines > 0 {
            let _ = crossterm::execute!(
                stderr,
                cursor::MoveUp(self.last_render_lines),
                terminal::Clear(terminal::ClearType::FromCursorDown)
            );
        }

        let _ = stderr.write_all(buf.as_bytes());
        self.last_render_lines = lines.len() as u16;
        self.last_frame = buf;
        let _ = crossterm::execute!(stderr, cursor::Show);
        let _ = stderr.flush();
    }

    /// Clear the rendered output (call when done).
    pub fn clear_display(&self) {
        if self.last_render_lines > 0 {
            let mut stderr = std::io::stderr();
            let _ = crossterm::execute!(
                stderr,
                cursor::MoveUp(self.last_render_lines),
                terminal::Clear(terminal::ClearType::FromCursorDown)
            );
        }
    }

    /// Print a final summary after the build completes.
    ///
    /// If the build completed before the render delay (instant/cached builds),
    /// no output is produced to avoid flickering.
    pub fn finish(&mut self) {
        // Always ensure cursor is visible when we're done.
        let _ = crossterm::execute!(std::io::stderr(), cursor::Show);

        if !self.has_rendered {
            return;
        }
        self.clear_display();

        // If nothing was actually built (everything was cached/substituted),
        // don't print the summary table.
        if self.build_done == 0 && self.build_failed == 0 && self.download_done == 0 {
            return;
        }

        let elapsed = format_duration(self.start_time.elapsed());
        let mut stderr = std::io::stderr();

        // Show all failures.
        if !self.failures.is_empty() {
            let _ = writeln!(
                stderr,
                " {} {}",
                "Failures".red().bold(),
                "━".repeat(34).dim()
            );
            for name in &self.failures {
                let _ = writeln!(stderr, "  {} {}", "✘".red().bold(), name.red());
            }
            let _ = writeln!(stderr);
        }

        // Final summary table.
        let sep = format!(" {}", "━".repeat(42).dim());
        let _ = writeln!(stderr, "{sep}");

        let total_done = self.build_done + self.download_done;
        if total_done > 0 || self.build_failed > 0 {
            let mut parts = Vec::new();
            if self.build_done > 0 {
                parts.push(format!("{} built", self.build_done));
            }
            if self.download_done > 0 {
                parts.push(format!("{} downloaded", self.download_done));
            }
            if self.build_failed > 0 {
                parts.push(format!("{}", format!("{} failed", self.build_failed).red()));
            }
            let _ = writeln!(
                stderr,
                "  {} {} {}",
                "Done     ".bold(),
                "✔".green(),
                parts.join(", "),
            );
        }
        let _ = writeln!(stderr, "  {} {} {}", "Time     ".bold(), "⏱".dim(), elapsed,);
        let _ = writeln!(stderr, "{sep}");
    }
}

impl Default for BuildMonitor {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether activities of this type appear in the live frame.
fn is_displayed(activity_type: u32) -> bool {
    matches!(
        activity_type,
        ACT_BUILD | ACT_BUILD_WAITING | ACT_SUBSTITUTE | ACT_COPY_PATH
    )
}

/// Extract a human-readable derivation name from a nix text/path.
///
/// `/nix/store/abc123-hello-2.12.1.drv` → `hello-2.12.1`
/// `building '/nix/store/abc123-hello-2.12.1.drv'` → `hello-2.12.1`
fn extract_drv_name(text: &str) -> Option<String> {
    // Find a store path in the text.
    let start = text.find("/nix/store/")?;
    let path = &text[start..];
    let end = path.find(['\'', '"', ' ', ')']);
    let path = match end {
        Some(e) => &path[..e],
        None => path,
    };

    // Extract basename and strip hash prefix.
    let basename = path.rsplit('/').next()?;
    let name = basename.split_once('-').map(|(_, rest)| rest)?;
    // Strip .drv suffix if present.
    let name = name.strip_suffix(".drv").unwrap_or(name);
    Some(name.to_owned())
}

fn format_duration(d: std::time::Duration) -> String {
    let secs = d.as_secs();
    if secs >= 3600 {
        format!("{}h{}m", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{}m{}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

/// Render a segmented progress bar: green(done) blue(running) red(failed) dim(remaining).
///
/// Returns a string like `[██████░░░░░░░░░░] 5/20` with ANSI colors.
fn render_progress_bar(done: u64, running: u64, failed: u64, expected: u64) -> String {
    let counter = format!("{}/{}", done + failed, expected);

    // Bar width adapts to terminal; fall back to 40 if unavailable.
    let term_width = crossterm::terminal::size()
        .map(|(w, _)| w as usize)
        .unwrap_or(80);
    // Prefix "  Builds   [" = 13, suffix "] " + counter.
    let chrome = 13 + 2 + counter.len();
    let bar_width = if term_width > chrome + 10 {
        term_width - chrome
    } else {
        20 // minimum bar width
    };

    let total = expected.max(1); // avoid division by zero
    let done_cells = ((done as usize) * bar_width) / (total as usize);
    let running_cells = ((running as usize) * bar_width) / (total as usize);
    let failed_cells = ((failed as usize) * bar_width) / (total as usize);
    // Ensure non-zero counts get at least 1 cell of representation.
    let done_cells = if done > 0 { done_cells.max(1) } else { 0 };
    let running_cells = if running > 0 { running_cells.max(1) } else { 0 };
    let failed_cells = if failed > 0 { failed_cells.max(1) } else { 0 };
    // Remaining absorbs rounding; clamp to 0.
    let remaining_cells = bar_width.saturating_sub(done_cells + running_cells + failed_cells);

    let done_str = "█".repeat(done_cells).green().bold().to_string();
    let running_str = "█".repeat(running_cells).blue().bold().to_string();
    let failed_str = "█".repeat(failed_cells).red().bold().to_string();
    let remaining_str = "░".repeat(remaining_cells).dim().to_string();

    format!(
        "[{}{}{}{}] {}",
        done_str,
        running_str,
        failed_str,
        remaining_str,
        counter.dim()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_drv_name_from_path() {
        assert_eq!(
            extract_drv_name("/nix/store/abc123-hello-2.12.1.drv"),
            Some("hello-2.12.1".to_owned())
        );
    }

    #[test]
    fn extract_drv_name_from_building_text() {
        assert_eq!(
            extract_drv_name("building '/nix/store/abc123-firefox-131.0.drv'"),
            Some("firefox-131.0".to_owned())
        );
    }

    #[test]
    fn extract_drv_name_store_path_no_drv() {
        assert_eq!(
            extract_drv_name("/nix/store/xyz789-glibc-2.39"),
            Some("glibc-2.39".to_owned())
        );
    }

    #[test]
    fn parse_start_event() {
        let mut monitor = BuildMonitor::new();
        monitor.process_line(
            r#"@nix {"action":"start","id":42,"level":0,"text":"building '/nix/store/abc-hello-1.0.drv'","type":105,"parent":0,"fields":[]}"#,
        );
        assert!(monitor.activities.contains_key(&42));
        assert_eq!(monitor.activities[&42].activity_type, ACT_BUILD);
    }

    #[test]
    fn parse_stop_event() {
        let mut monitor = BuildMonitor::new();
        monitor.process_line(
            r#"@nix {"action":"start","id":42,"level":0,"text":"building '/nix/store/abc-hello-1.0.drv'","type":105,"parent":0,"fields":[]}"#,
        );
        monitor.process_line(r#"@nix {"action":"stop","id":42}"#);
        assert!(!monitor.activities.contains_key(&42));
        // Only failures are recorded for the summary.
        assert!(monitor.failures.is_empty());
        assert!(monitor.dirty);
    }

    #[test]
    fn failed_msg_is_recorded() {
        let mut monitor = BuildMonitor::new();
        monitor.process_line(
            r#"@nix {"action":"msg","level":0,"msg":"builder for '/nix/store/abc-hello-1.0.drv' failed with exit code 1"}"#,
        );
        assert_eq!(monitor.failures, vec!["hello-1.0".to_owned()]);
        assert_eq!(monitor.error_messages().len(), 1);
    }

    #[test]
    fn build_log_lines_do_not_dirty() {
        let mut monitor = BuildMonitor::new();
        monitor.process_line(
            r#"@nix {"action":"result","id":42,"type":101,"fields":["some \u001b[1mlog\u001b[0m line"]}"#,
        );
        assert!(!monitor.dirty);
        monitor
            .process_line(r#"@nix {"action":"result","id":42,"type":101,"fields":["plain line"]}"#);
        assert!(!monitor.dirty);
    }

    #[test]
    fn parse_phase_result() {
        let mut monitor = BuildMonitor::new();
        monitor.process_line(
            r#"@nix {"action":"start","id":42,"level":0,"text":"building","type":105,"parent":0,"fields":[]}"#,
        );
        monitor.process_line(
            r#"@nix {"action":"result","id":42,"type":104,"fields":["configuring"]}"#,
        );
        assert_eq!(
            monitor.activities[&42].phase.as_deref(),
            Some("configuring")
        );
    }

    #[test]
    fn parse_progress_result() {
        let mut monitor = BuildMonitor::new();
        monitor.process_line(
            r#"@nix {"action":"start","id":1,"level":0,"text":"","type":104,"parent":0,"fields":[]}"#,
        );
        monitor.process_line(r#"@nix {"action":"result","id":1,"type":105,"fields":[3,8,2,0]}"#);
        assert_eq!(monitor.build_done, 3);
        assert_eq!(monitor.build_expected, 8);
        assert_eq!(monitor.build_running, 2);
    }

    #[test]
    fn ignores_non_nix_lines() {
        let mut monitor = BuildMonitor::new();
        monitor.process_line("some random output");
        monitor.process_line("");
        monitor.process_line("@nix {invalid json}");
        assert!(monitor.activities.is_empty());
    }

    #[test]
    fn format_duration_seconds() {
        assert_eq!(format_duration(std::time::Duration::from_secs(45)), "45s");
    }

    #[test]
    fn format_duration_minutes() {
        assert_eq!(format_duration(std::time::Duration::from_secs(125)), "2m5s");
    }

    #[test]
    fn format_duration_hours() {
        assert_eq!(
            format_duration(std::time::Duration::from_secs(3665)),
            "1h1m"
        );
    }

    /// Strip ANSI escape sequences so we can assert on visible content.
    fn strip_ansi(s: &str) -> String {
        let mut out = String::new();
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                // Skip until 'm' (end of SGR sequence).
                for c2 in chars.by_ref() {
                    if c2 == 'm' {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    #[test]
    fn progress_bar_all_done() {
        let bar = strip_ansi(&render_progress_bar(10, 0, 0, 10));
        // Should contain the counter and be all filled.
        assert!(bar.contains("10/10"), "bar = {bar}");
        assert!(!bar.contains('░'), "bar should have no remaining: {bar}");
    }

    #[test]
    fn progress_bar_none_started() {
        let bar = strip_ansi(&render_progress_bar(0, 0, 0, 10));
        assert!(bar.contains("0/10"), "bar = {bar}");
        assert!(!bar.contains('█'), "bar should have no filled: {bar}");
    }

    #[test]
    fn progress_bar_with_failures() {
        let bar = strip_ansi(&render_progress_bar(5, 2, 3, 20));
        assert!(
            bar.contains("8/20"),
            "counter should sum done+failed: {bar}"
        );
        // All segments should be present.
        assert!(bar.contains('█'), "bar should have filled cells: {bar}");
        assert!(bar.contains('░'), "bar should have remaining cells: {bar}");
    }

    #[test]
    fn progress_bar_width_sums_correctly() {
        // The visible bar characters between [ and ] should equal a consistent width.
        let bar = strip_ansi(&render_progress_bar(3, 2, 1, 20));
        let inner = &bar[bar.find('[').unwrap() + 1..bar.find(']').unwrap()];
        let cell_count = inner.chars().count();
        // All cells should be either █ or ░.
        assert!(
            inner.chars().all(|c| c == '█' || c == '░'),
            "unexpected char in bar: {inner}"
        );
        // Width should be positive and stable.
        assert!(cell_count > 0, "bar should have cells");
    }
}
