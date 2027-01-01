use std::collections::HashMap;

use ekapkgs_nix::manifest::{ManifestEntry, PackageManifest};
use ekapkgs_nix::store::{self, PathInfoEntry};

use super::meta::EvalMeta;

// ---------------------------------------------------------------------------
// Internal types
// ---------------------------------------------------------------------------

pub(super) struct SbomComponent {
    pub(super) bom_ref: String,
    pub(super) pname: String,
    pub(super) version: String,
    pub(super) description: String,
    pub(super) homepage: String,
    pub(super) licenses: Vec<SbomLicense>,
    pub(super) store_paths: Vec<String>,
    pub(super) nar_size: u64,
    pub(super) role: String,
    pub(super) source: String,
    pub(super) cpe: Option<String>,
    pub(super) purl: Option<String>,
    pub(super) source_provenance: Vec<String>,
    pub(super) known_vulnerabilities: Vec<String>,
    pub(super) changelog: String,
    pub(super) main_program: String,
    pub(super) src_urls: Vec<String>,
    pub(super) position: String,
}

pub(super) struct SbomLicense {
    pub(super) spdx_id: Option<String>,
    pub(super) name: String,
}

// ---------------------------------------------------------------------------
// Component construction
// ---------------------------------------------------------------------------

pub(super) fn build_manifest_index(
    manifest: Option<&PackageManifest>,
) -> HashMap<String, &ManifestEntry> {
    let mut index = HashMap::new();
    if let Some(m) = manifest {
        for entry in &m.packages {
            index.insert(entry.store_path.clone(), entry);

            // Also index by output paths so transitive deps can match.
            for output_path in entry.outputs.values() {
                if output_path != &entry.store_path {
                    index.insert(output_path.clone(), entry);
                }
            }
        }
    }
    index
}

pub(super) fn build_component(
    entry: &PathInfoEntry,
    manifest_index: &HashMap<String, &ManifestEntry>,
    eval_index: &HashMap<String, &EvalMeta>,
) -> SbomComponent {
    let bom_ref = store::store_path_hash(&entry.path)
        .unwrap_or("unknown")
        .to_owned();

    if let Some(manifest_entry) = manifest_index.get(&entry.path) {
        SbomComponent {
            bom_ref,
            pname: manifest_entry.pname.clone(),
            version: manifest_entry.version.clone(),
            description: manifest_entry.description.clone(),
            homepage: manifest_entry.homepage.clone(),
            licenses: manifest_entry
                .license
                .iter()
                .map(|l| SbomLicense {
                    spdx_id: l.spdx_id.clone(),
                    name: l.full_name.clone(),
                })
                .collect(),
            store_paths: vec![entry.path.clone()],
            nar_size: entry.nar_size,
            role: manifest_entry.role.clone(),
            source: manifest_entry.source.clone(),
            cpe: manifest_entry.cpe.clone(),
            purl: manifest_entry.purl.clone(),
            source_provenance: manifest_entry.source_provenance.clone(),
            known_vulnerabilities: manifest_entry.known_vulnerabilities.clone(),
            changelog: manifest_entry.changelog.clone(),
            main_program: manifest_entry.main_program.clone(),
            src_urls: Vec::new(),
            position: String::new(),
        }
    } else if let Some(eval_meta) = eval_index.get(&entry.path) {
        SbomComponent {
            bom_ref,
            pname: eval_meta.pname.clone(),
            version: eval_meta.version.clone(),
            description: eval_meta.description.clone(),
            homepage: eval_meta.homepage.clone(),
            licenses: eval_meta
                .license
                .iter()
                .map(|l| SbomLicense {
                    spdx_id: l.spdx_id.clone(),
                    name: l.full_name.clone(),
                })
                .collect(),
            store_paths: vec![entry.path.clone()],
            nar_size: entry.nar_size,
            role: String::new(),
            source: String::new(),
            cpe: eval_meta.cpe.clone(),
            purl: eval_meta.purl.clone(),
            source_provenance: eval_meta.source_provenance.clone(),
            known_vulnerabilities: Vec::new(),
            changelog: eval_meta.changelog.clone(),
            main_program: eval_meta.main_program.clone(),
            src_urls: eval_meta.src_urls.clone(),
            position: eval_meta.position.clone(),
        }
    } else {
        // Heuristic fallback.
        let (pname, version) = store::parse_store_path_name(&entry.path);
        SbomComponent {
            bom_ref,
            pname: pname.to_owned(),
            version: version.to_owned(),
            description: String::new(),
            homepage: String::new(),
            licenses: Vec::new(),
            store_paths: vec![entry.path.clone()],
            nar_size: entry.nar_size,
            role: String::new(),
            source: String::new(),
            cpe: None,
            purl: None,
            source_provenance: Vec::new(),
            known_vulnerabilities: Vec::new(),
            changelog: String::new(),
            main_program: String::new(),
            src_urls: Vec::new(),
            position: String::new(),
        }
    }
}

/// Merge components that share the same `(pname, version)` into a single
/// entry. Multi-output nix packages produce one store path per output;
/// this collapses them into one SBOM component with aggregated size and
/// all store paths listed.
pub(super) fn coalesce_components(components: Vec<SbomComponent>) -> Vec<SbomComponent> {
    let mut result: Vec<SbomComponent> = Vec::new();
    let mut key_to_idx: HashMap<(String, String), usize> = HashMap::new();

    for c in components {
        let key = (c.pname.clone(), c.version.clone());
        if let Some(&idx) = key_to_idx.get(&key) {
            let existing = &mut result[idx];
            existing.nar_size += c.nar_size;
            existing.store_paths.extend(c.store_paths);

            // Keep the richest metadata.
            if existing.description.is_empty() && !c.description.is_empty() {
                existing.description = c.description;
            }
            if existing.homepage.is_empty() && !c.homepage.is_empty() {
                existing.homepage = c.homepage;
            }
            if existing.changelog.is_empty() && !c.changelog.is_empty() {
                existing.changelog = c.changelog;
            }
            if existing.main_program.is_empty() && !c.main_program.is_empty() {
                existing.main_program = c.main_program;
            }
            if existing.licenses.is_empty() && !c.licenses.is_empty() {
                existing.licenses = c.licenses;
            }
            if existing.cpe.is_none() && c.cpe.is_some() {
                existing.cpe = c.cpe;
            }
            if existing.purl.is_none() && c.purl.is_some() {
                existing.purl = c.purl;
            }
            if existing.role.is_empty() && !c.role.is_empty() {
                existing.role = c.role;
            }
            if existing.source.is_empty() && !c.source.is_empty() {
                existing.source = c.source;
            }
            if existing.source_provenance.is_empty() && !c.source_provenance.is_empty() {
                existing.source_provenance = c.source_provenance;
            }
            if existing.src_urls.is_empty() && !c.src_urls.is_empty() {
                existing.src_urls = c.src_urls;
            }
            if existing.position.is_empty() && !c.position.is_empty() {
                existing.position = c.position;
            }
            existing
                .known_vulnerabilities
                .extend(c.known_vulnerabilities);
        } else {
            key_to_idx.insert(key, result.len());
            result.push(c);
        }
    }

    result
}

#[cfg(test)]
mod tests {
    use ekapkgs_nix::manifest;

    use super::*;

    #[test]
    fn build_component_with_manifest() {
        let entry = PathInfoEntry {
            path: "/nix/store/abc123-nginx-1.26.2".into(),
            nar_size: 1024,
            closure_size: 0,
            references: Vec::new(),
        };

        let manifest_entry = ManifestEntry {
            pname: "nginx".into(),
            version: "1.26.2".into(),
            store_path: "/nix/store/abc123-nginx-1.26.2".into(),
            outputs: HashMap::new(),
            license: vec![manifest::LicenseInfo {
                spdx_id: Some("BSD-2-Clause".into()),
                full_name: "BSD 2-clause".into(),
            }],
            description: "HTTP server".into(),
            homepage: "https://nginx.org".into(),
            role: "service".into(),
            source: "services.nginx".into(),
            cpe: Some("cpe:2.3:a:f5:nginx:1.26.2:*:*:*:*:*:*:*".into()),
            purl: Some("pkg:nix/nixpkgs/nginx@1.26.2".into()),
            source_provenance: vec!["fromSource".into()],
            known_vulnerabilities: Vec::new(),
            changelog: "https://nginx.org/en/CHANGES".into(),
            main_program: "nginx".into(),
        };

        let mut index = HashMap::new();
        index.insert("/nix/store/abc123-nginx-1.26.2".to_owned(), &manifest_entry);

        let eval_index = HashMap::new();
        let component = build_component(&entry, &index, &eval_index);
        assert_eq!(component.pname, "nginx");
        assert_eq!(component.version, "1.26.2");
        assert_eq!(component.role, "service");
        assert_eq!(component.licenses.len(), 1);
        assert_eq!(
            component.licenses[0].spdx_id.as_deref(),
            Some("BSD-2-Clause")
        );
    }

    #[test]
    fn build_component_heuristic_fallback() {
        let entry = PathInfoEntry {
            path: "/nix/store/xyz789-curl-8.5.0".into(),
            nar_size: 512,
            closure_size: 0,
            references: Vec::new(),
        };

        let index = HashMap::new();
        let eval_index = HashMap::new();
        let component = build_component(&entry, &index, &eval_index);
        assert_eq!(component.pname, "curl");
        assert_eq!(component.version, "8.5.0");
        assert!(component.role.is_empty());
        assert!(component.licenses.is_empty());
    }
}
