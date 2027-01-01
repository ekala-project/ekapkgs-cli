use std::collections::HashMap;

use ekapkgs_nix::NixCommand;
use serde::Deserialize;

// ---------------------------------------------------------------------------
// Nix eval --apply metadata extraction
// ---------------------------------------------------------------------------

/// Metadata extracted from a nix package via `nix eval --apply`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct EvalMeta {
    pub(super) pname: String,
    pub(super) version: String,
    pub(super) description: String,
    pub(super) homepage: String,
    pub(super) changelog: String,
    pub(super) main_program: String,
    pub(super) license: Vec<EvalLicense>,
    pub(super) cpe: Option<String>,
    pub(super) purl: Option<String>,
    #[serde(default)]
    pub(super) position: String,
    #[serde(default)]
    pub(super) source_provenance: Vec<String>,
    #[serde(default)]
    pub(super) src_urls: Vec<String>,
    #[serde(default)]
    pub(super) store_paths: HashMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct EvalLicense {
    pub(super) spdx_id: Option<String>,
    pub(super) full_name: String,
}

/// Nix expression fragment that extracts SBOM-relevant metadata from a package.
const EXTRACT_META_NIX: &str = r#"
  p: let
    meta = p.meta or {};
    identifiers = meta.identifiers or {};
    license = meta.license or null;
    licenses = if builtins.isList license then license
               else if license != null then [ license ]
               else [];
    rawProv = meta.sourceProvenance or [];
    provenance = builtins.map (s:
      if builtins.isAttrs s then s.shortName or "unknown"
      else builtins.toString s
    ) rawProv;
    src = p.src or null;
    srcUrls = if src != null
      then (src.urls or (if src ? url then [ src.url ] else []))
      else [];
  in {
    pname = p.pname or (builtins.parseDrvName (p.name or "unknown")).name;
    version = p.version or (builtins.parseDrvName (p.name or "unknown")).version;
    description = meta.description or "";
    homepage = meta.homepage or "";
    changelog = meta.changelog or "";
    mainProgram = meta.mainProgram or "";
    license = map (l: {
      spdxId = l.spdxId or null;
      fullName = l.fullName or "unknown";
    }) licenses;
    cpe = identifiers.cpe or null;
    purl = identifiers.purl or null;
    position = meta.position or "";
    sourceProvenance = provenance;
    srcUrls = srcUrls;
    storePaths = builtins.listToAttrs (map (o: {
      name = o;
      value = builtins.unsafeDiscardStringContext (builtins.toString p.${o});
    }) (p.outputs or [ "out" ]));
  }
"#;

/// Nix expression that recursively walks build dependencies and collects
/// metadata for each package in the build closure.
const EXTRACT_CLOSURE_META_NIX: &str = r#"
  pkg: let
    extractMeta = EXTRACT_META_PLACEHOLDER;

    getDrvKey = p:
      builtins.unsafeDiscardStringContext (builtins.toString (p.drvPath or p.outPath or p));

    depAttrs = [
      "buildInputs" "nativeBuildInputs" "propagatedBuildInputs"
      "propagatedNativeBuildInputs" "depsBuildBuild"
    ];

    getDeps = p:
      builtins.concatLists (map (attr:
        let val = p.${attr} or []; in
        if builtins.isList val then builtins.filter builtins.isAttrs val
        else []
      ) depAttrs);

    node = p: { key = getDrvKey p; inherit p; };

  in map (x: extractMeta x.p) (builtins.genericClosure {
    startSet = [ (node pkg) ];
    operator = x: map node (getDeps x.p);
  })
"#;

/// Evaluate package metadata for a single installable via `nix eval --apply`.
pub(super) fn eval_package_meta(installable: &str) -> Option<EvalMeta> {
    let result: Result<EvalMeta, _> = NixCommand::new(&["eval", "--json"])
        .arg(installable)
        .arg("--apply")
        .arg(EXTRACT_META_NIX)
        .json();

    match result {
        Ok(meta) => Some(meta),
        Err(e) => {
            tracing::debug!("Failed to eval package meta: {e}");
            None
        },
    }
}

/// Evaluate metadata for all packages in the build closure via `nix eval --apply`.
pub(super) fn eval_closure_meta(installable: &str) -> Option<Vec<EvalMeta>> {
    let apply_expr = EXTRACT_CLOSURE_META_NIX.replace("EXTRACT_META_PLACEHOLDER", EXTRACT_META_NIX);

    let result: Result<Vec<EvalMeta>, _> = NixCommand::new(&["eval", "--json"])
        .arg(installable)
        .arg("--apply")
        .arg(&apply_expr)
        .json();

    match result {
        Ok(metas) => {
            tracing::info!("Eval found metadata for {} packages", metas.len());
            Some(metas)
        },
        Err(e) => {
            tracing::debug!("Failed to eval closure meta: {e}");
            None
        },
    }
}

/// Build a store-path-keyed index from eval metadata.
pub(super) fn build_eval_meta_index(metas: &[EvalMeta]) -> HashMap<String, &EvalMeta> {
    let mut index = HashMap::new();
    for meta in metas {
        for store_path in meta.store_paths.values() {
            index.insert(store_path.clone(), meta);
        }
    }
    index
}
