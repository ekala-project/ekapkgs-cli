use std::fmt;

use tracing::Level;
use tracing::metadata::LevelFilter;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::FormatFields;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use yansi::Paint;

/// Custom formatter that produces nh-style colored log prefixes:
/// - `>` (green) for info
/// - `!` (yellow) for warnings
/// - `ERROR` (red) for errors
/// - `DEBUG` (blue) for debug
struct PrefixFormatter;

impl<S, N> tracing_subscriber::fmt::FormatEvent<S, N> for PrefixFormatter
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &tracing_subscriber::fmt::FmtContext<'_, S, N>,
        mut writer: tracing_subscriber::fmt::format::Writer<'_>,
        event: &tracing::Event<'_>,
    ) -> fmt::Result {
        let meta = event.metadata();

        match *meta.level() {
            Level::ERROR => write!(writer, "{} ", "ERROR".red().bold())?,
            Level::WARN => write!(writer, "{} ", "!".yellow().bold())?,
            Level::INFO => write!(writer, "{} ", ">".green().bold())?,
            Level::DEBUG => write!(writer, "{} ", "DEBUG".blue())?,
            Level::TRACE => write!(writer, "{} ", "TRACE".dim())?,
        }

        ctx.format_fields(writer.by_ref(), event)?;
        writeln!(writer)
    }
}

/// The crates whose debug and trace output `-v` and `-vv` turn on. Other
/// crates (hyper, h2, iroh, ...) stay at `info` so their internals don't
/// drown ours.
const OWN_CRATES: &[&str] = &[
    "ekapkgs",
    "ekapkgs_serve",
    "ekapkgs_nix",
    "ekapkgs_ui",
    "ekapkgs_protocol",
    "ekaos_switch",
];

/// Initialize the logging subscriber with the colored prefix formatter.
///
/// Logs go to stderr, so stdout carries only a command's output (a store
/// path, JSON, an SBOM) and can be piped or redirected.
///
/// The level is `info`, raised by `-v` (debug), `-vv` (trace) and lowered
/// by `-q` (warn), `-qq` (error), `-qqq` (off). `RUST_LOG`, when set,
/// replaces it entirely.
///
/// Also decides whether to color output, for logs and for the colored text
/// commands print themselves; see [`color_enabled`].
pub fn init(verbosity: &clap_verbosity_flag::Verbosity<clap_verbosity_flag::InfoLevel>) {
    let color = color_enabled();
    yansi::whenever(yansi::Condition::cached(color));

    let filter = match std::env::var("RUST_LOG") {
        Ok(directives) if !directives.is_empty() => EnvFilter::builder().parse_lossy(directives),
        _ => EnvFilter::builder().parse_lossy(default_directives(verbosity.filter())),
    };

    let fmt_layer = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_ansi(color)
        .event_format(PrefixFormatter);

    tracing_subscriber::registry()
        .with(filter)
        .with(fmt_layer)
        .init();
}

/// `EnvFilter` directives for a verbosity level.
fn default_directives(level: clap_verbosity_flag::VerbosityFilter) -> String {
    use clap_verbosity_flag::VerbosityFilter;

    let own = match level {
        VerbosityFilter::Off => return LevelFilter::OFF.to_string(),
        VerbosityFilter::Error => return LevelFilter::ERROR.to_string(),
        VerbosityFilter::Warn => return LevelFilter::WARN.to_string(),
        VerbosityFilter::Info => return LevelFilter::INFO.to_string(),
        VerbosityFilter::Debug => LevelFilter::DEBUG,
        VerbosityFilter::Trace => LevelFilter::TRACE,
    };
    let mut directives = vec![LevelFilter::INFO.to_string()];
    directives.extend(OWN_CRATES.iter().map(|krate| format!("{krate}={own}")));
    directives.join(",")
}

/// Whether to color output.
///
/// `NO_COLOR` turns color off and `CLICOLOR_FORCE` turns it on. Otherwise
/// output is colored only when both stdout and stderr are terminals, so
/// `ekapkgs cache list | grep x` and `ekapkgs closure sbom > sbom.json`
/// get plain text.
fn color_enabled() -> bool {
    use std::io::IsTerminal;

    let set = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty() && v != "0");
    if set("NO_COLOR") {
        return false;
    }
    if set("CLICOLOR_FORCE") {
        return true;
    }
    std::io::stdout().is_terminal() && std::io::stderr().is_terminal()
}

#[cfg(test)]
mod tests {
    use clap_verbosity_flag::VerbosityFilter;

    use super::*;

    #[test]
    fn quiet_levels_apply_to_everything() {
        assert_eq!(default_directives(VerbosityFilter::Info), "info");
        assert_eq!(default_directives(VerbosityFilter::Warn), "warn");
        assert_eq!(default_directives(VerbosityFilter::Error), "error");
        assert_eq!(default_directives(VerbosityFilter::Off), "off");
    }

    #[test]
    fn verbose_levels_apply_to_own_crates_only() {
        let directives = default_directives(VerbosityFilter::Debug);
        assert!(directives.starts_with("info,"));
        assert!(directives.contains("ekapkgs=debug"));
        assert!(directives.contains("ekaos_switch=debug"));
        assert!(default_directives(VerbosityFilter::Trace).contains("ekapkgs_nix=trace"));
        // Every directive must parse.
        let _ = EnvFilter::builder()
            .parse(&directives)
            .expect("valid directives");
    }
}
