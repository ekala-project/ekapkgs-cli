use std::collections::HashMap;
use std::io::Write;

use ekapkgs_nix::store::{self, PathInfoEntry};
use serde::Serialize;

use super::component::SbomComponent;
use super::utc_timestamp;

// ---------------------------------------------------------------------------
// CycloneDX 1.7 JSON output
// ---------------------------------------------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CycloneDxBom {
    bom_format: &'static str,
    spec_version: &'static str,
    version: u32,
    serial_number: String,
    metadata: CdxMetadata,
    components: Vec<CdxComponent>,
    dependencies: Vec<CdxDependency>,
}

#[derive(Serialize)]
struct CdxMetadata {
    timestamp: String,
    tools: CdxTools,
    component: CdxComponent,
}

/// CycloneDX 1.6+ tools format using `components` array.
#[derive(Serialize)]
struct CdxTools {
    components: Vec<CdxToolComponent>,
}

#[derive(Serialize)]
struct CdxToolComponent {
    #[serde(rename = "type")]
    component_type: &'static str,
    name: String,
    version: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CdxComponent {
    #[serde(rename = "type")]
    component_type: &'static str,
    #[serde(rename = "bom-ref")]
    bom_ref: String,
    name: String,
    version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    /// CPE 2.3 identifier for vulnerability matching.
    #[serde(skip_serializing_if = "Option::is_none")]
    cpe: Option<String>,
    /// Package URL identifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    purl: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    licenses: Vec<CdxLicenseChoice>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    external_references: Vec<CdxExternalRef>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    properties: Vec<CdxProperty>,
}

#[derive(Serialize)]
struct CdxLicenseChoice {
    license: CdxLicense,
}

#[derive(Serialize)]
struct CdxLicense {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
}

#[derive(Serialize)]
struct CdxExternalRef {
    #[serde(rename = "type")]
    ref_type: &'static str,
    url: String,
}

#[derive(Serialize)]
struct CdxProperty {
    name: String,
    value: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CdxDependency {
    #[serde(rename = "ref")]
    dep_ref: String,
    depends_on: Vec<String>,
}

pub(super) fn write_cyclonedx(
    writer: impl Write,
    installable: &str,
    root_path: &str,
    components: &[SbomComponent],
    closure_entries: &[PathInfoEntry],
) -> color_eyre::Result<()> {
    let serial = format!("urn:uuid:{}", uuid::Uuid::new_v4());
    let timestamp = utc_timestamp();

    let root_bom_ref = store::store_path_hash(root_path)
        .unwrap_or("root")
        .to_owned();

    // Find the coalesced component matching the root to use its full metadata.
    let root_coalesced = components
        .iter()
        .find(|c| c.store_paths.iter().any(|p| p == root_path));

    let root_component = if let Some(rc) = root_coalesced {
        let mut cdx = component_to_cdx(rc);
        cdx.component_type = "application";
        cdx.bom_ref = root_bom_ref.clone();
        cdx.name = installable.to_owned();
        cdx
    } else {
        CdxComponent {
            component_type: "application",
            bom_ref: root_bom_ref.clone(),
            name: installable.to_owned(),
            version: String::new(),
            description: None,
            cpe: None,
            purl: None,
            licenses: Vec::new(),
            external_references: Vec::new(),
            properties: vec![CdxProperty {
                name: "nix:output_path".into(),
                value: root_path.to_owned(),
            }],
        }
    };

    let cdx_components: Vec<CdxComponent> = components
        .iter()
        .filter(|c| !c.store_paths.iter().any(|p| p == root_path))
        .map(component_to_cdx)
        .collect();

    // Build dependency graph from closure references.
    let hash_set: HashMap<&str, &str> = closure_entries
        .iter()
        .filter_map(|e| {
            let hash = store::store_path_hash(&e.path)?;
            Some((e.path.as_str(), hash))
        })
        .collect();

    let dependencies: Vec<CdxDependency> = closure_entries
        .iter()
        .filter_map(|entry| {
            let dep_ref = store::store_path_hash(&entry.path)?.to_owned();
            let depends_on: Vec<String> = entry
                .references
                .iter()
                .filter(|r| r.as_str() != entry.path)
                .filter_map(|r| hash_set.get(r.as_str()).map(|h| (*h).to_owned()))
                .collect();
            if depends_on.is_empty() {
                return None;
            }
            Some(CdxDependency {
                dep_ref,
                depends_on,
            })
        })
        .collect();

    let bom = CycloneDxBom {
        bom_format: "CycloneDX",
        spec_version: "1.7",
        version: 1,
        serial_number: serial,
        metadata: CdxMetadata {
            timestamp,
            tools: CdxTools {
                components: vec![CdxToolComponent {
                    component_type: "application",
                    name: "ekapkgs".into(),
                    version: env!("CARGO_PKG_VERSION").into(),
                }],
            },
            component: root_component,
        },
        components: cdx_components,
        dependencies,
    };

    serde_json::to_writer_pretty(writer, &bom)?;
    Ok(())
}

fn component_to_cdx(c: &SbomComponent) -> CdxComponent {
    let licenses: Vec<CdxLicenseChoice> = c
        .licenses
        .iter()
        .map(|l| CdxLicenseChoice {
            license: CdxLicense {
                id: l.spdx_id.clone(),
                name: if l.spdx_id.is_some() {
                    None
                } else {
                    Some(l.name.clone())
                },
            },
        })
        .collect();

    let mut external_refs = Vec::new();
    if !c.homepage.is_empty() {
        external_refs.push(CdxExternalRef {
            ref_type: "website",
            url: c.homepage.clone(),
        });
    }
    if !c.changelog.is_empty() {
        external_refs.push(CdxExternalRef {
            ref_type: "release-notes",
            url: c.changelog.clone(),
        });
    }

    // Add source or binary distribution references.
    let is_binary = c
        .source_provenance
        .iter()
        .any(|s| s.contains("binary") || s.contains("Binary"));
    let dist_type = if is_binary {
        "distribution"
    } else {
        "source-distribution"
    };
    for url in &c.src_urls {
        external_refs.push(CdxExternalRef {
            ref_type: dist_type,
            url: url.clone(),
        });
    }

    let mut properties: Vec<CdxProperty> = c
        .store_paths
        .iter()
        .map(|p| CdxProperty {
            name: "nix:output_path".into(),
            value: p.clone(),
        })
        .collect();
    if c.nar_size > 0 {
        properties.push(CdxProperty {
            name: "nix:nar_size".into(),
            value: c.nar_size.to_string(),
        });
    }
    if !c.role.is_empty() {
        properties.push(CdxProperty {
            name: "nix:role".into(),
            value: c.role.clone(),
        });
    }
    if !c.source.is_empty() {
        properties.push(CdxProperty {
            name: "nix:source".into(),
            value: c.source.clone(),
        });
    }
    if !c.source_provenance.is_empty() {
        properties.push(CdxProperty {
            name: "nix:sourceProvenance".into(),
            value: c.source_provenance.join(","),
        });
    }
    if !c.main_program.is_empty() {
        properties.push(CdxProperty {
            name: "nix:mainProgram".into(),
            value: c.main_program.clone(),
        });
    }
    if !c.position.is_empty() {
        properties.push(CdxProperty {
            name: "nix:position".into(),
            value: c.position.clone(),
        });
    }
    for cve in &c.known_vulnerabilities {
        properties.push(CdxProperty {
            name: "nix:knownVulnerability".into(),
            value: cve.clone(),
        });
    }

    let component_type = if c.main_program.is_empty() {
        "library"
    } else {
        "application"
    };

    CdxComponent {
        component_type,
        bom_ref: c.bom_ref.clone(),
        name: c.pname.clone(),
        version: c.version.clone(),
        description: if c.description.is_empty() {
            None
        } else {
            Some(c.description.clone())
        },
        cpe: c.cpe.clone(),
        purl: c.purl.clone(),
        licenses,
        external_references: external_refs,
        properties,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::sbom::component::SbomLicense;

    #[test]
    fn cyclonedx_serialization() {
        let components = vec![SbomComponent {
            bom_ref: "abc123".into(),
            pname: "hello".into(),
            version: "2.10".into(),
            description: "A program that produces a familiar greeting".into(),
            homepage: "https://www.gnu.org/software/hello/".into(),
            licenses: vec![SbomLicense {
                spdx_id: Some("GPL-3.0-or-later".into()),
                name: "GNU GPLv3+".into(),
            }],
            store_paths: vec!["/nix/store/abc123-hello-2.10".into()],
            nar_size: 1024,
            role: "user".into(),
            source: "environment.systemPackages".into(),
            cpe: Some("cpe:2.3:a:gnu:hello:2.10:*:*:*:*:*:*:*".into()),
            purl: Some("pkg:nix/nixpkgs/hello@2.10".into()),
            source_provenance: vec!["fromSource".into()],
            known_vulnerabilities: Vec::new(),
            changelog: String::new(),
            main_program: "hello".into(),
            src_urls: Vec::new(),
            position: String::new(),
        }];

        let closure_entries = vec![PathInfoEntry {
            path: "/nix/store/abc123-hello-2.10".into(),
            nar_size: 1024,
            closure_size: 0,
            references: Vec::new(),
        }];

        let mut buf = Vec::new();
        write_cyclonedx(
            &mut buf,
            "nixpkgs#hello",
            "/nix/store/abc123-hello-2.10",
            &components,
            &closure_entries,
        )
        .unwrap();

        let json: serde_json::Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(json["bomFormat"], "CycloneDX");
        assert_eq!(json["specVersion"], "1.7");
        assert!(
            json["serialNumber"]
                .as_str()
                .unwrap()
                .starts_with("urn:uuid:")
        );
        assert_eq!(
            json["metadata"]["tools"]["components"][0]["name"],
            "ekapkgs"
        );
        // Root component is in metadata, not in components list (filtered out).
        assert_eq!(json["components"].as_array().unwrap().len(), 0);
    }
}
