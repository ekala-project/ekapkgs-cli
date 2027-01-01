//! Imperative package manifests (`home-packages.toml`,
//! `system-packages.toml`) and the home services manifest.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::config::{
    Named, TomlFile, add_named, default_flake, default_manifest_version, merge_named, remove_named,
};

// ---------------------------------------------------------------------------
// Home package manifest
// ---------------------------------------------------------------------------
/// Which imperative package manifest a [`PackageManifest`] is.
pub trait PackageScope: Clone {
    /// File name of the manifest under the config directory.
    const FILE_NAME: &'static str;
}

/// `~/.config/ekapkgs/home-packages.toml`.
#[derive(Debug, Clone, Copy, Default)]
pub struct HomeScope;

impl PackageScope for HomeScope {
    const FILE_NAME: &'static str = "home-packages.toml";
}

/// `~/.config/ekapkgs/system-packages.toml`.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemScope;

impl PackageScope for SystemScope {
    const FILE_NAME: &'static str = "system-packages.toml";
}

/// Imperative package manifest, stored at `~/.config/ekapkgs/<S::FILE_NAME>`.
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(bound = "")]
pub struct PackageManifest<S> {
    #[serde(default = "default_manifest_version")]
    pub version: u32,
    #[serde(default = "default_flake")]
    pub flake: String,
    #[serde(default)]
    pub packages: Vec<PackageEntry>,
    #[serde(skip)]
    scope: std::marker::PhantomData<S>,
}

/// Imperative home package manifest (`home-packages.toml`).
pub type HomePackages = PackageManifest<HomeScope>;
/// Imperative system package manifest (`system-packages.toml`).
pub type SystemPackages = PackageManifest<SystemScope>;

impl<S> Default for PackageManifest<S> {
    fn default() -> Self {
        Self {
            version: default_manifest_version(),
            flake: default_flake(),
            packages: Vec::new(),
            scope: std::marker::PhantomData,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct PackageEntry {
    pub name: String,
    /// Overrides the manifest-level default flake for this package.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flake: Option<String>,
    /// ISO 8601 timestamp of when this package was added.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added_at: Option<String>,
    /// Who or what added this package (e.g., "user", "claude-code").
    /// Auto-detected from `$EKAPKGS_CALLER` if set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added_by: Option<String>,
}

impl Named for PackageEntry {
    fn name(&self) -> &str {
        &self.name
    }
}

/// Get the current ISO 8601 timestamp for provenance metadata.
pub fn provenance_timestamp() -> String {
    jiff::Timestamp::now()
        .strftime("%Y-%m-%dT%H:%M:%S%:z")
        .to_string()
}

/// Get the caller label from `$EKAPKGS_CALLER`, defaulting to "user".
pub fn provenance_caller() -> String {
    std::env::var("EKAPKGS_CALLER").unwrap_or_else(|_| "user".to_owned())
}

impl<S: PackageScope> TomlFile for PackageManifest<S> {
    fn path() -> PathBuf {
        crate::dirs::config_dir().join(S::FILE_NAME)
    }
}

impl<S> PackageManifest<S> {
    /// Add a package if it is not already present. Returns `true` if added.
    pub fn add(&mut self, entry: PackageEntry) -> bool {
        add_named(&mut self.packages, entry)
    }

    /// Remove a package by name. Returns `true` if it was present.
    pub fn remove(&mut self, name: &str) -> bool {
        remove_named(&mut self.packages, name)
    }

    /// Merge `imported` entries in; imported entries win on name conflict.
    pub fn merge(&mut self, imported: Vec<PackageEntry>) {
        merge_named(&mut self.packages, imported);
    }

    /// Whether a package called `name` is in the manifest.
    pub fn contains(&self, name: &str) -> bool {
        self.packages.iter().any(|p| p.name == name)
    }

    /// Resolve the full nix installable for a package entry.
    pub fn resolve_installable(&self, entry: &PackageEntry) -> String {
        let flake = entry.flake.as_deref().unwrap_or(&self.flake);
        format!("{flake}#{}", entry.name)
    }
}

// ---------------------------------------------------------------------------
// Home services manifest
// ---------------------------------------------------------------------------

/// Imperative user service manifest stored at `~/.config/ekapkgs/home-services.toml`.
///
/// Each entry describes a user service and its configuration. The `config`
/// field is a free-form TOML table whose keys correspond to service option
/// paths from the `ServiceOptionsSchema`.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct HomeServices {
    #[serde(default = "default_manifest_version")]
    pub version: u32,
    #[serde(default = "default_flake")]
    pub flake: String,
    #[serde(default)]
    pub services: Vec<HomeServiceEntry>,
}

impl Default for HomeServices {
    fn default() -> Self {
        Self {
            version: default_manifest_version(),
            flake: default_flake(),
            services: Vec::new(),
        }
    }
}

/// A single service entry in the manifest.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct HomeServiceEntry {
    pub name: String,
    #[serde(default = "default_true")]
    pub enable: bool,
    /// Overrides the manifest-level default flake for this service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flake: Option<String>,
    /// Service configuration options. Keys are dot-path option names
    /// (e.g., `command`, `ports.http.port`, `settings.permitRootLogin`).
    /// Validated against the `ServiceOptionsSchema` at the CLI level.
    #[serde(default, skip_serializing_if = "toml::Table::is_empty")]
    pub config: toml::Table,
}

fn default_true() -> bool {
    true
}

impl Named for HomeServiceEntry {
    fn name(&self) -> &str {
        &self.name
    }
}

impl TomlFile for HomeServices {
    fn path() -> PathBuf {
        crate::dirs::config_dir().join("home-services.toml")
    }
}

impl HomeServices {
    /// Add a service if it is not already present. Returns `true` if added.
    pub fn add(&mut self, entry: HomeServiceEntry) -> bool {
        add_named(&mut self.services, entry)
    }

    /// Remove a service by name. Returns `true` if it was present.
    pub fn remove(&mut self, name: &str) -> bool {
        remove_named(&mut self.services, name)
    }

    /// Merge `imported` entries in; imported entries win on name conflict.
    pub fn merge(&mut self, imported: Vec<HomeServiceEntry>) {
        merge_named(&mut self.services, imported);
    }

    /// Find a service by name (mutable).
    pub fn get_mut(&mut self, name: &str) -> Option<&mut HomeServiceEntry> {
        self.services.iter_mut().find(|s| s.name == name)
    }

    /// Find a service by name.
    pub fn get(&self, name: &str) -> Option<&HomeServiceEntry> {
        self.services.iter().find(|s| s.name == name)
    }
}

impl HomeServiceEntry {
    /// Set a dot-separated config key to a TOML value.
    ///
    /// For example, `set_config("ports.http.port", toml::Value::Integer(8080))`
    /// creates the nested table structure `[config.ports.http]` with `port = 8080`.
    pub fn set_config(&mut self, key: &str, value: toml::Value) {
        let segments: Vec<&str> = key.split('.').collect();
        let mut table = &mut self.config;
        for &seg in &segments[..segments.len() - 1] {
            // Navigate or create intermediate tables.
            if !table.contains_key(seg) {
                table.insert(seg.to_owned(), toml::Value::Table(toml::Table::new()));
            }
            table = table
                .get_mut(seg)
                .unwrap()
                .as_table_mut()
                .expect("intermediate config key is not a table");
        }
        let leaf = segments.last().expect("empty key");
        table.insert((*leaf).to_owned(), value);
    }

    /// Remove a dot-separated config key. Returns `true` if it existed.
    pub fn unset_config(&mut self, key: &str) -> bool {
        let segments: Vec<&str> = key.split('.').collect();
        let mut table = &mut self.config;
        for &seg in &segments[..segments.len() - 1] {
            match table.get_mut(seg).and_then(|v| v.as_table_mut()) {
                Some(t) => table = t,
                None => return false,
            }
        }
        let leaf = segments.last().expect("empty key");
        table.remove(*leaf).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // -----------------------------------------------------------------------
    // HomePackages
    // -----------------------------------------------------------------------

    #[test]
    fn home_packages_default() {
        let hp = HomePackages::default();
        assert_eq!(hp.version, 1);
        assert_eq!(hp.flake, "nixpkgs");
        assert!(hp.packages.is_empty());
    }

    #[test]
    fn home_packages_add_and_dedup() {
        let mut hp = HomePackages::default();
        let entry = PackageEntry {
            name: "hello".into(),
            flake: None,
            added_at: None,
            added_by: None,
        };
        assert!(hp.add(entry.clone()));
        assert!(!hp.add(entry)); // duplicate
        assert_eq!(hp.packages.len(), 1);
    }

    #[test]
    fn home_packages_remove() {
        let mut hp = HomePackages::default();
        hp.add(PackageEntry {
            name: "hello".into(),
            flake: None,
            added_at: None,
            added_by: None,
        });
        hp.add(PackageEntry {
            name: "world".into(),
            flake: None,
            added_at: None,
            added_by: None,
        });
        assert!(hp.remove("hello"));
        assert!(!hp.remove("hello")); // already gone
        assert_eq!(hp.packages.len(), 1);
        assert_eq!(hp.packages[0].name, "world");
    }

    #[test]
    fn home_packages_resolve_installable_default_flake() {
        let hp = HomePackages::default();
        let entry = PackageEntry {
            name: "ripgrep".into(),
            flake: None,
            added_at: None,
            added_by: None,
        };
        assert_eq!(hp.resolve_installable(&entry), "nixpkgs#ripgrep");
    }

    #[test]
    fn home_packages_resolve_installable_override_flake() {
        let hp = HomePackages::default();
        let entry = PackageEntry {
            name: "my-tool".into(),
            flake: Some("github:user/repo".into()),
            added_at: None,
            added_by: None,
        };
        assert_eq!(hp.resolve_installable(&entry), "github:user/repo#my-tool");
    }

    #[test]
    fn home_packages_toml_roundtrip() {
        let mut hp = HomePackages::default();
        hp.add(PackageEntry {
            name: "jq".into(),
            flake: None,
            added_at: None,
            added_by: None,
        });
        hp.add(PackageEntry {
            name: "special".into(),
            flake: Some("github:foo/bar".into()),
            added_at: None,
            added_by: None,
        });

        let toml_str = toml::to_string_pretty(&hp).unwrap();
        let parsed: HomePackages = toml::from_str(&toml_str).unwrap();
        assert_eq!(parsed.packages.len(), 2);
        assert_eq!(parsed.packages[0].name, "jq");
        assert!(parsed.packages[0].flake.is_none());
        assert_eq!(parsed.packages[1].name, "special");
        assert_eq!(parsed.packages[1].flake.as_deref(), Some("github:foo/bar"));
    }

    #[test]
    fn home_packages_deserialize_minimal() {
        let toml_str = r#"
            [[packages]]
            name = "hello"
        "#;
        let hp: HomePackages = toml::from_str(toml_str).unwrap();
        assert_eq!(hp.version, 1);
        assert_eq!(hp.flake, "nixpkgs");
        assert_eq!(hp.packages.len(), 1);
    }

    #[test]
    fn package_manifest_toml_matches_the_old_layout() {
        // The on-disk layout of the separate home/system manifest structs
        // that `PackageManifest` replaced.
        #[derive(Serialize)]
        struct Old {
            version: u32,
            flake: String,
            packages: Vec<PackageEntry>,
        }

        let mut sp = SystemPackages::default();
        sp.add(PackageEntry {
            name: "jq".into(),
            flake: Some("github:foo/bar".into()),
            added_at: Some("2026-01-01T00:00:00+00:00".into()),
            added_by: Some("user".into()),
        });
        sp.add(PackageEntry {
            name: "hello".into(),
            flake: None,
            added_at: None,
            added_by: None,
        });
        let old = Old {
            version: sp.version,
            flake: sp.flake.clone(),
            packages: sp.packages.clone(),
        };
        assert_eq!(
            toml::to_string_pretty(&sp).unwrap(),
            toml::to_string_pretty(&old).unwrap()
        );
        assert!(HomePackages::path().ends_with("home-packages.toml"));
        assert!(SystemPackages::path().ends_with("system-packages.toml"));
    }

    #[test]
    fn merge_replaces_by_name_and_appends() {
        let entry = |name: &str, flake: Option<&str>| PackageEntry {
            name: name.into(),
            flake: flake.map(Into::into),
            added_at: None,
            added_by: None,
        };
        let mut hp = HomePackages::default();
        hp.add(entry("a", None));
        hp.add(entry("b", None));
        hp.merge(vec![entry("a", Some("x")), entry("c", None)]);
        let names: Vec<&str> = hp.packages.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["b", "a", "c"]);
        assert_eq!(hp.packages[1].flake.as_deref(), Some("x"));
    }

    // -----------------------------------------------------------------------
    // SystemPackages (mirrors HomePackages structure)
    // -----------------------------------------------------------------------

    #[test]
    fn system_packages_add_remove() {
        let mut sp = SystemPackages::default();
        assert!(sp.add(PackageEntry {
            name: "htop".into(),
            flake: None,
            added_at: None,
            added_by: None,
        }));
        assert!(!sp.add(PackageEntry {
            name: "htop".into(),
            flake: None,
            added_at: None,
            added_by: None,
        }));
        assert!(sp.remove("htop"));
        assert!(!sp.remove("htop"));
    }

    #[test]
    fn system_packages_resolve_installable() {
        let sp = SystemPackages {
            flake: "my-flake".into(),
            ..SystemPackages::default()
        };
        let entry = PackageEntry {
            name: "vim".into(),
            flake: None,
            added_at: None,
            added_by: None,
        };
        assert_eq!(sp.resolve_installable(&entry), "my-flake#vim");
    }

    // -----------------------------------------------------------------------
    // HomeServices
    // -----------------------------------------------------------------------

    #[test]
    fn home_services_default() {
        let hs = HomeServices::default();
        assert_eq!(hs.version, 1);
        assert_eq!(hs.flake, "nixpkgs");
        assert!(hs.services.is_empty());
    }

    #[test]
    fn home_services_add_remove() {
        let mut hs = HomeServices::default();
        let entry = HomeServiceEntry {
            name: "my-api".into(),
            enable: true,
            flake: None,
            config: toml::Table::new(),
        };
        assert!(hs.add(entry.clone()));
        assert!(!hs.add(entry)); // duplicate
        assert_eq!(hs.services.len(), 1);

        assert!(hs.remove("my-api"));
        assert!(!hs.remove("my-api")); // already removed
        assert!(hs.services.is_empty());
    }

    #[test]
    fn home_services_get() {
        let mut hs = HomeServices::default();
        hs.add(HomeServiceEntry {
            name: "sshd".into(),
            enable: true,
            flake: None,
            config: toml::Table::new(),
        });
        assert!(hs.get("sshd").is_some());
        assert!(hs.get("nonexistent").is_none());
        assert!(hs.get_mut("sshd").is_some());
    }

    #[test]
    fn home_service_entry_set_unset_config() {
        let mut entry = HomeServiceEntry {
            name: "test".into(),
            enable: true,
            flake: None,
            config: toml::Table::new(),
        };

        // Set a simple key
        entry.set_config("command", toml::Value::String("/bin/test".into()));
        assert_eq!(
            entry.config.get("command").unwrap().as_str().unwrap(),
            "/bin/test"
        );

        // Set a nested key
        entry.set_config("ports.http.port", toml::Value::Integer(8080));
        let ports = entry.config.get("ports").unwrap().as_table().unwrap();
        let http = ports.get("http").unwrap().as_table().unwrap();
        assert_eq!(http.get("port").unwrap().as_integer().unwrap(), 8080);

        // Unset a leaf key
        assert!(entry.unset_config("ports.http.port"));
        let ports = entry.config.get("ports").unwrap().as_table().unwrap();
        let http = ports.get("http").unwrap().as_table().unwrap();
        assert!(!http.contains_key("port"));

        // Unset non-existent key
        assert!(!entry.unset_config("nonexistent.key"));
    }

    #[test]
    fn home_services_roundtrip_toml() {
        let mut hs = HomeServices::default();
        let mut entry = HomeServiceEntry {
            name: "my-api".into(),
            enable: true,
            flake: Some("github:user/repo".into()),
            config: toml::Table::new(),
        };
        entry.set_config("command", toml::Value::String("/bin/my-api".into()));
        entry.set_config("description", toml::Value::String("My API".into()));
        entry.set_config("ports.http.port", toml::Value::Integer(8080));
        hs.add(entry);

        let toml_str = toml::to_string_pretty(&hs).unwrap();
        let parsed: HomeServices = toml::from_str(&toml_str).unwrap();
        assert_eq!(parsed.services.len(), 1);
        assert_eq!(parsed.services[0].name, "my-api");
        assert!(parsed.services[0].enable);
        assert_eq!(
            parsed.services[0].flake.as_deref(),
            Some("github:user/repo")
        );
        assert_eq!(
            parsed.services[0]
                .config
                .get("command")
                .unwrap()
                .as_str()
                .unwrap(),
            "/bin/my-api"
        );
    }

    #[test]
    fn home_services_enable_disable() {
        let mut hs = HomeServices::default();
        hs.add(HomeServiceEntry {
            name: "svc".into(),
            enable: true,
            flake: None,
            config: toml::Table::new(),
        });

        // Disable
        hs.get_mut("svc").unwrap().enable = false;
        assert!(!hs.get("svc").unwrap().enable);

        // Enable
        hs.get_mut("svc").unwrap().enable = true;
        assert!(hs.get("svc").unwrap().enable);
    }
}
