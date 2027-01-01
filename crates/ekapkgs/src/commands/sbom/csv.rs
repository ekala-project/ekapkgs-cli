use std::io::Write;

use super::component::SbomComponent;

// ---------------------------------------------------------------------------
// CSV output
// ---------------------------------------------------------------------------

pub(super) fn write_csv(
    mut writer: impl Write,
    components: &[SbomComponent],
) -> color_eyre::Result<()> {
    writeln!(
        writer,
        "pname,version,license,role,source,store_path,nar_size"
    )?;
    for c in components {
        let license_str: String = c
            .licenses
            .iter()
            .map(|l| l.spdx_id.as_deref().unwrap_or(&l.name))
            .collect::<Vec<_>>()
            .join(";");
        writeln!(
            writer,
            "{},{},{},{},{},{},{}",
            csv_escape(&c.pname),
            csv_escape(&c.version),
            csv_escape(&license_str),
            csv_escape(&c.role),
            csv_escape(&c.source),
            csv_escape(&c.store_paths.join(" ")),
            c.nar_size,
        )?;
    }
    Ok(())
}

pub(super) fn csv_escape(s: &str) -> String {
    if s.contains(',') || s.contains('"') || s.contains('\n') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_escape_plain() {
        assert_eq!(csv_escape("hello"), "hello");
    }

    #[test]
    fn csv_escape_with_comma() {
        assert_eq!(csv_escape("a,b"), "\"a,b\"");
    }

    #[test]
    fn csv_escape_with_quotes() {
        assert_eq!(csv_escape("a\"b"), "\"a\"\"b\"");
    }
}
