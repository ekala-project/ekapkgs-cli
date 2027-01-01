use ekapkgs_nix::NixCommand;
use rusqlite::Connection;
use yansi::Paint;

use super::open_or_generate_db;

// ---------------------------------------------------------------------------
// Option search
// ---------------------------------------------------------------------------

#[derive(serde::Deserialize, serde::Serialize)]
pub(super) struct OptionSearchEntry {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default, rename = "type")]
    option_type: String,
    #[serde(default)]
    default: serde_json::Value,
    #[serde(default)]
    example: serde_json::Value,
    #[serde(default)]
    declarations: Vec<String>,
    #[serde(default)]
    read_only: bool,
}

/// Escape a string for use inside nix double quotes.
fn escape_nix_string(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\t', "\\t")
        .replace("${", "\\${")
}

pub(super) fn generate_option_entries(flake: &str) -> color_eyre::Result<Vec<OptionSearchEntry>> {
    let escaped_flake = escape_nix_string(flake);
    let expr = format!(
        r#"
        let
          flake = builtins.getFlake "{escaped_flake}";
          pkgs = flake.legacyPackages.${{builtins.currentSystem}} or flake.pkgs.${{builtins.currentSystem}} or (import <nixpkgs> {{}});
          lib = pkgs.lib;
          eval = flake.config or
                 (if builtins.hasAttr "options" flake then flake else
                  if builtins.hasAttr "ekaosConfigurations" flake then
                    (builtins.head (builtins.attrValues flake.ekaosConfigurations))
                  else
                    {{ options = {{}}; }});
          optionsList = lib.optionAttrSetToDocList (eval.options or {{}});
          filtered = builtins.filter (o: !(o.internal or false) && !(o.visible or true == false)) optionsList;
          mapped = map (o: {{
            name = o.name;
            description = o.description or "";
            type = o.type or "unspecified";
            default = builtins.tryEval (builtins.toJSON (o.default or null));
            example = builtins.tryEval (builtins.toJSON (o.example or null));
            declarations = o.declarations or [];
            readOnly = o.readOnly or false;
          }}) filtered;
        in builtins.toJSON mapped
        "#
    );

    let output = NixCommand::new(&["eval"])
        .arg("--impure")
        .arg("--expr")
        .arg(&expr)
        .output();

    match output {
        Ok(out) => {
            let raw = String::from_utf8_lossy(&out.stdout);
            let unquoted: String = serde_json::from_str(raw.trim())?;
            let entries: Vec<OptionSearchEntry> = serde_json::from_str(&unquoted)?;
            Ok(entries)
        },
        Err(_) => {
            tracing::warn!("Could not evaluate options for {flake}, using empty index");
            Ok(Vec::new())
        },
    }
}

pub(super) fn insert_options(
    conn: &Connection,
    entries: &[OptionSearchEntry],
) -> color_eyre::Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    insert_options_in(&tx, entries)?;
    tx.commit()?;
    Ok(())
}

fn insert_options_in(conn: &Connection, entries: &[OptionSearchEntry]) -> color_eyre::Result<()> {
    let mut stmt = conn.prepare(
        "INSERT OR REPLACE INTO options (name, description, type, default_val, example, \
         declarations, read_only)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?;

    for opt in entries {
        let declarations = if opt.declarations.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&opt.declarations).unwrap_or_default())
        };
        let default_val = if opt.default.is_null() {
            None
        } else {
            Some(opt.default.to_string())
        };
        let example_val = if opt.example.is_null() {
            None
        } else {
            Some(opt.example.to_string())
        };

        stmt.execute(rusqlite::params![
            opt.name,
            if opt.description.is_empty() {
                None
            } else {
                Some(&opt.description)
            },
            if opt.option_type.is_empty() {
                None
            } else {
                Some(&opt.option_type)
            },
            default_val,
            example_val,
            declarations,
            opt.read_only as i32,
        ])?;
    }
    Ok(())
}

pub(super) fn cmd_options(
    query: &str,
    flake: &str,
    json_output: bool,
    limit: usize,
) -> color_eyre::Result<()> {
    let conn = open_or_generate_db(flake)?;

    let like_pattern = format!("%{}%", query.to_lowercase());
    let mut stmt = conn.prepare(
        "SELECT name, description, type, default_val, example, declarations, read_only
         FROM options
         WHERE LOWER(name) LIKE ?1 OR LOWER(description) LIKE ?1",
    )?;

    let entries: Vec<OptionSearchEntry> = stmt
        .query_map([&like_pattern], |row| {
            let declarations_json: Option<String> = row.get(5)?;
            let declarations: Vec<String> = declarations_json
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            let default_str: Option<String> = row.get(3)?;
            let default_val = default_str
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or(serde_json::Value::Null);
            let example_str: Option<String> = row.get(4)?;
            let example_val = example_str
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or(serde_json::Value::Null);
            Ok(OptionSearchEntry {
                name: row.get(0)?,
                description: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                option_type: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                default: default_val,
                example: example_val,
                declarations,
                read_only: row.get::<_, i32>(6)? != 0,
            })
        })?
        .filter_map(Result::ok)
        .collect();

    let query_lower = query.to_lowercase();
    let mut results: Vec<(u8, OptionSearchEntry)> = entries
        .into_iter()
        .map(|e| {
            let name_lower = e.name.to_lowercase();
            let desc_lower = e.description.to_lowercase();
            let score = if name_lower == query_lower {
                0
            } else if name_lower.starts_with(&query_lower) {
                1
            } else if name_lower.contains(&query_lower) {
                2
            } else if desc_lower.contains(&query_lower) {
                3
            } else {
                4
            };
            (score, e)
        })
        .collect();

    results.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.name.cmp(&b.1.name)));
    results.truncate(limit);

    if json_output {
        let out: Vec<&OptionSearchEntry> = results.iter().map(|(_, e)| e).collect();
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    if results.is_empty() {
        println!("No options matching '{query}'.");
        return Ok(());
    }

    for (_, entry) in &results {
        println!("{}", entry.name.bold());
        if !entry.option_type.is_empty() {
            println!("  {}: {}", "Type".dim(), entry.option_type);
        }
        if !entry.description.is_empty() {
            let desc = if entry.description.len() > 200 {
                format!("{}...", &entry.description[..200])
            } else {
                entry.description.clone()
            };
            println!("  {}", desc);
        }
        if !entry.default.is_null() {
            let default_str = entry.default.as_str().unwrap_or("(complex)");
            if default_str.len() <= 80 {
                println!("  {}: {}", "Default".dim(), default_str);
            }
        }
        println!();
    }
    println!("{} result(s)", results.len());

    Ok(())
}
