//! A fresh Nix store fed only by a signed `file://` cache.
//!
//! Each [`FreshEnv`] gets its own temporary directory holding:
//!
//! - `flake/`: a copy of `fixtures/flakes/closure` with its own salt, so its two out-paths
//!   (`default`, which refers to `dep`) are new every run;
//! - `cache/`: a `file://` binary cache holding both outputs, signed with a key generated for this
//!   environment;
//! - `fresh/`: the root of the store `local?root=<dir>/fresh`, which does not exist until the first
//!   nix command creates it;
//! - `etc/nix.conf`: the only nix config the commands read. Its store is the fresh store, its only
//!   substituter the cache, and its only trusted key the environment's own;
//! - `home/`: `HOME` and `XDG_*` for every command, so no user config or `EKAPKGS_*` override
//!   applies.
//!
//! The fixture's derivations fail if built, so an output can only appear in
//! the fresh store by substitution. The harness writes the outputs to the
//! cache directly (NAR, narinfo, then `nix store sign`) and evaluates their
//! out-paths in a separate throwaway store, so the host store is never
//! touched.
//!
//! With [`Builder::negotiated`], an `ekapkgs-serve` serves the cache, the
//! client is configured to use it, and nix gets no substituter at all: only
//! the negotiated path can deliver the outputs.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use ekapkgs_nix::nar::{NarDirectoryEntry, NarNode, write_nar};
use tempfile::TempDir;

use crate::serve::Serve;
use crate::{Outcome, cargo_bin, fixtures_dir, isolated_command, make_writable};

/// How long one nix or ekapkgs command may take before it is killed.
const TIMEOUT: Duration = Duration::from_secs(180);

/// The program the fixture puts in `bin/`.
pub const FIXTURE_PROGRAM: &str = "ekapkgs-fixture";

/// Options for a [`FreshEnv`].
#[derive(Debug, Clone, Default)]
pub struct Builder {
    salt: Option<String>,
    unpushed: bool,
    negotiated: bool,
}

impl Builder {
    /// Use this salt instead of a random one. Two environments with the same
    /// salt have the same out-paths (but separate stores and caches).
    pub fn salt(mut self, salt: &str) -> Self {
        self.salt = Some(salt.to_owned());
        self
    }

    /// Use the salt checked in with the fixture, which pins the out-paths.
    pub fn pinned(self) -> Self {
        let salt = std::fs::read_to_string(fixtures_dir().join("flakes/closure/salt"))
            .expect("read pinned salt");
        self.salt(salt.trim())
    }

    /// Leave the fixture's outputs out of the cache.
    pub fn unpushed(mut self) -> Self {
        self.unpushed = true;
        self
    }

    /// Serve the cache with `ekapkgs-serve`, configure the client to use it,
    /// and give nix no substituter.
    pub fn negotiated(mut self) -> Self {
        self.negotiated = true;
        self
    }

    pub fn build(self) -> FreshEnv {
        FreshEnv::create(self)
    }
}

/// A fresh store, its cache, and runners for `nix` and `ekapkgs` against them.
pub struct FreshEnv {
    root: TempDir,
    salt: String,
    system: String,
    out_path: String,
    dep_path: String,
    server: Option<Serve>,
}

impl FreshEnv {
    /// An environment with a random salt and the fixture in the cache.
    pub fn new() -> Self {
        Self::builder().build()
    }

    pub fn builder() -> Builder {
        Builder::default()
    }

    fn create(opts: Builder) -> Self {
        let root = TempDir::new().expect("create fresh env dir");
        let salt = opts.salt.unwrap_or_else(random_salt);
        let mut env = Self {
            root,
            salt,
            system: String::new(),
            out_path: String::new(),
            dep_path: String::new(),
            server: None,
        };
        for sub in ["home", "cwd", "etc", "tmp", "cache"] {
            std::fs::create_dir_all(env.dir(sub)).unwrap();
        }
        env.write_flake();
        env.generate_key();
        if opts.negotiated {
            let server = Serve::filesystem(&env.dir("cache"), &env.dir("key.sec"));
            let config_dir = env.dir("home/.config/ekapkgs");
            std::fs::create_dir_all(&config_dir).unwrap();
            std::fs::write(config_dir.join("config.toml"), server.client_config()).unwrap();
            env.server = Some(server);
        }
        env.write_nix_conf(!opts.negotiated);
        env.evaluate_out_paths();
        env.write_cache(!opts.unpushed);

        assert!(
            !env.fresh_root().exists(),
            "fresh store {} exists before first use",
            env.fresh_root().display()
        );
        env
    }

    fn dir(&self, rel: &str) -> PathBuf {
        self.root.path().join(rel)
    }

    /// The salt in the fixture's derivation names.
    pub fn salt(&self) -> &str {
        &self.salt
    }

    /// The flake directory (a temporary copy of the fixture).
    pub fn flake_dir(&self) -> PathBuf {
        self.dir("flake")
    }

    /// The fixture's installable, `path:<flake>#default`.
    pub fn installable(&self) -> String {
        format!("path:{}#default", self.flake_dir().display())
    }

    /// The `file://` URL of the cache.
    pub fn cache_url(&self) -> String {
        format!("file://{}", self.dir("cache").display())
    }

    /// The URL of the `ekapkgs-serve` in front of the cache, if negotiated.
    pub fn server_url(&self) -> Option<String> {
        self.server.as_ref().map(Serve::url)
    }

    /// The fresh store's URI.
    pub fn store_uri(&self) -> String {
        format!("local?root={}", self.fresh_root().display())
    }

    fn fresh_root(&self) -> PathBuf {
        self.dir("fresh")
    }

    /// The fixture's main output, which provides `bin/ekapkgs-fixture`.
    pub fn out_path(&self) -> &str {
        &self.out_path
    }

    /// The fixture's runtime closure: the main output and its dependency.
    pub fn closure(&self) -> [&str; 2] {
        [&self.out_path, &self.dep_path]
    }

    /// The text `ekapkgs-fixture` prints when run with no arguments. Reading
    /// it needs the dependency, so seeing it proves the whole closure is
    /// there.
    pub fn greeting(&self) -> String {
        format!("hello from the ekapkgs fixture ({})", self.salt)
    }

    /// Store paths physically present in the fresh store.
    pub fn fresh_store_paths(&self) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(self.fresh_root().join("nix/store")) else {
            return Vec::new();
        };
        let mut paths: Vec<String> = entries
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| !name.starts_with('.'))
            .map(|name| format!("/nix/store/{name}"))
            .collect();
        paths.sort();
        paths
    }

    /// Whether nix considers `path` valid in the fresh store.
    pub fn valid_in_fresh_store(&self, path: &str) -> bool {
        self.run_nix(&["path-info", path]).success()
    }

    /// `PATH` for commands: the caller's, so the real `nix` (and `iets`, if
    /// installed) are found.
    fn path_var() -> OsString {
        std::env::var_os("PATH").unwrap_or_default()
    }

    /// `PROGRAM` with this environment's isolation (cleared environment,
    /// private home and nix config), from its temporary working directory.
    pub fn command(&self, program: impl AsRef<OsStr>) -> Command {
        let mut cmd = isolated_command(program, &self.dir("home"), &Self::path_var());
        cmd.env("NIX_CONF_DIR", self.dir("etc"))
            .env("NIX_USER_CONF_FILES", self.dir("etc/nix.conf"))
            .env("TMPDIR", self.dir("tmp"))
            .current_dir(self.dir("cwd"));
        cmd
    }

    /// `nix ARGS...` in this environment, from its temporary working
    /// directory.
    pub fn nix<S: AsRef<OsStr>>(&self, args: &[S]) -> Command {
        let mut cmd = self.command("nix");
        cmd.args(args);
        cmd
    }

    /// `ekapkgs ARGS...` in this environment, from its temporary working
    /// directory.
    pub fn ekapkgs<S: AsRef<OsStr>>(&self, args: &[S]) -> Command {
        let mut cmd = self.command(cargo_bin("ekapkgs"));
        cmd.args(args);
        cmd
    }

    pub fn run_nix<S: AsRef<OsStr>>(&self, args: &[S]) -> Outcome {
        crate::run(&mut self.nix(args), TIMEOUT)
    }

    pub fn run_ekapkgs<S: AsRef<OsStr>>(&self, args: &[S]) -> Outcome {
        crate::run(&mut self.ekapkgs(args), TIMEOUT)
    }

    /// Run `cmd` (from [`nix`](Self::nix) or [`ekapkgs`](Self::ekapkgs)).
    pub fn run(&self, cmd: &mut Command) -> Outcome {
        crate::run(cmd, TIMEOUT)
    }

    /// `ekapkgs build <installable> ARGS...`
    pub fn build(&self, args: &[&str]) -> Outcome {
        self.run_ekapkgs(&self.verb_args("build", args)[..])
    }

    /// `nix build <installable> ARGS...`, the baseline for [`build`](Self::build).
    pub fn nix_build(&self, args: &[&str]) -> Outcome {
        self.run_nix(&self.verb_args("build", args)[..])
    }

    /// `ekapkgs run <installable> -- ARGS...`
    pub fn run_fixture(&self, args: &[&str]) -> Outcome {
        self.run_ekapkgs(&self.run_args(args)[..])
    }

    /// `nix run <installable> -- ARGS...`
    pub fn nix_run_fixture(&self, args: &[&str]) -> Outcome {
        self.run_nix(&self.run_args(args)[..])
    }

    /// `ekapkgs shell <installable> -- -c ARGS...`
    pub fn shell(&self, command: &[&str]) -> Outcome {
        let installable = self.installable();
        let mut args = vec!["shell", installable.as_str(), "--", "-c"];
        args.extend_from_slice(command);
        self.run_ekapkgs(&args)
    }

    /// `nix shell <installable> -c ARGS...`
    pub fn nix_shell(&self, command: &[&str]) -> Outcome {
        let installable = self.installable();
        let mut args = vec!["shell", installable.as_str(), "-c"];
        args.extend_from_slice(command);
        self.run_nix(&args)
    }

    fn verb_args(&self, verb: &str, args: &[&str]) -> Vec<String> {
        let mut argv = vec![verb.to_owned(), self.installable()];
        argv.extend(args.iter().map(|s| (*s).to_owned()));
        argv
    }

    fn run_args(&self, args: &[&str]) -> Vec<String> {
        let mut argv = vec!["run".to_owned(), self.installable(), "--".to_owned()];
        argv.extend(args.iter().map(|s| (*s).to_owned()));
        argv
    }

    // --- Setup ---

    fn write_flake(&self) {
        let src = fixtures_dir().join("flakes/closure");
        let dst = self.flake_dir();
        std::fs::create_dir_all(&dst).unwrap();
        for file in ["flake.nix", "flake.lock"] {
            std::fs::copy(src.join(file), dst.join(file)).unwrap();
        }
        std::fs::write(dst.join("salt"), format!("{}\n", self.salt)).unwrap();
    }

    fn generate_key(&self) {
        let name = format!("ekapkgs-test-{}", self.salt);
        let sec = self.dir("key.sec");
        let public = self.dir("key.pub");
        let mut cmd = self.command("nix-store");
        cmd.arg("--generate-binary-cache-key")
            .arg(&name)
            .arg(&sec)
            .arg(&public);
        crate::run(&mut cmd, TIMEOUT).assert_success("nix-store --generate-binary-cache-key");
    }

    fn public_key(&self) -> String {
        std::fs::read_to_string(self.dir("key.pub"))
            .unwrap()
            .trim()
            .to_owned()
    }

    fn write_nix_conf(&self, with_substituter: bool) {
        let substituters = if with_substituter {
            self.cache_url()
        } else {
            String::new()
        };
        let conf = format!(
            "\
store = {store}
substituters = {substituters}
trusted-public-keys = {key}
require-sigs = true
experimental-features = nix-command flakes
flake-registry =
fallback = false
warn-dirty = false
min-free = 0
",
            store = self.store_uri(),
            key = self.public_key(),
        );
        std::fs::write(self.dir("etc/nix.conf"), conf).unwrap();
    }

    /// Evaluate the fixture's out-paths in a throwaway store, so neither
    /// the fresh store nor the host store sees the evaluation.
    fn evaluate_out_paths(&mut self) {
        let stage = format!("local?root={}", self.dir("stage").display());
        let system = self.run_nix(&["--store", &stage, "config", "show", "system"]);
        system.assert_success("nix config show system");
        self.system = system.stdout_str().trim().to_owned();

        let attr = format!(
            "path:{}#packages.{}",
            self.flake_dir().display(),
            self.system
        );
        let paths = self.run_nix(&[
            "--store",
            &stage,
            "eval",
            "--json",
            &attr,
            "--apply",
            "p: { default = p.default.outPath; dep = p.dep.outPath; }",
        ]);
        paths.assert_success("evaluate fixture out-paths");
        let paths: serde_json::Value = serde_json::from_slice(&paths.stdout).unwrap();
        self.out_path = paths["default"].as_str().unwrap().to_owned();
        self.dep_path = paths["dep"].as_str().unwrap().to_owned();
    }

    /// Write `nix-cache-info` and, if `push`, both outputs, then sign them.
    fn write_cache(&self, push: bool) {
        let cache = self.dir("cache");
        std::fs::write(
            cache.join("nix-cache-info"),
            "StoreDir: /nix/store\nWantMassQuery: 1\nPriority: 30\n",
        )
        .unwrap();
        if !push {
            return;
        }
        std::fs::create_dir_all(cache.join("nar")).unwrap();

        let dep = dir(vec![(
            "share",
            dir(vec![(
                FIXTURE_PROGRAM,
                dir(vec![("greeting", file(&format!("{}\n", self.greeting())))]),
            )]),
        )]);
        let script = format!(
            "#!/bin/sh\n# ekapkgs test fixture ({salt})\nif [ \"$#\" -eq 0 ]; then\n\x20 IFS= \
             read -r greeting < {dep}/share/{FIXTURE_PROGRAM}/greeting\n\x20 printf '%s\\n' \
             \"$greeting\"\nfi\nfor a in \"$@\"; do printf '[%s]\\n' \"$a\"; done\n",
            salt = self.salt,
            dep = self.dep_path,
        );
        let main = dir(vec![(
            "bin",
            dir(vec![(
                FIXTURE_PROGRAM,
                NarNode::Regular {
                    executable: true,
                    data: script.into_bytes(),
                },
            )]),
        )]);

        write_narinfo(&cache, &self.dep_path, &dep, &[]);
        write_narinfo(&cache, &self.out_path, &main, &[&self.dep_path]);

        let url = self.cache_url();
        let key = self.dir("key.sec");
        let key = key.to_str().unwrap();
        self.run_nix(&[
            "store",
            "sign",
            "--store",
            &url,
            "--key-file",
            key,
            &self.out_path,
            &self.dep_path,
        ])
        .assert_success("sign the fixture in the cache");
    }
}

impl Default for FreshEnv {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for FreshEnv {
    fn drop(&mut self) {
        // Stop the server before its cache goes away.
        self.server = None;
        make_writable(self.root.path());
    }
}

/// Whether `path` is valid in the caller's own (host) store.
///
/// Runs the caller's `nix` with the caller's environment and config.
pub fn valid_in_host_store(path: &str) -> bool {
    let out = crate::run(
        Command::new("nix").args(["path-info", path]),
        Duration::from_secs(60),
    );
    if !out.success() {
        assert!(
            out.stderr.contains("is not valid"),
            "could not query the host store for {path}:\n{}",
            out.stderr
        );
    }
    out.success()
}

fn random_salt() -> String {
    use rand::Rng;
    const ALPHABET: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut rng = rand::thread_rng();
    let tail: String = (0..10)
        .map(|_| ALPHABET[rng.gen_range(0..ALPHABET.len())] as char)
        .collect();
    format!("r{tail}")
}

fn dir(entries: Vec<(&str, NarNode)>) -> NarNode {
    let mut entries: Vec<NarDirectoryEntry> = entries
        .into_iter()
        .map(|(name, node)| NarDirectoryEntry {
            name: name.to_owned(),
            node,
        })
        .collect();
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    NarNode::Directory { entries }
}

fn file(contents: &str) -> NarNode {
    NarNode::Regular {
        executable: false,
        data: contents.as_bytes().to_vec(),
    }
}

/// Write the NAR for `node` and an unsigned narinfo claiming it is
/// `store_path`, with `references`.
fn write_narinfo(cache: &Path, store_path: &str, node: &NarNode, references: &[&str]) {
    use sha2::Digest;

    let nar = write_nar(node);
    let hash = ekapkgs_nix::hash::nix32_encode(&sha2::Sha256::digest(&nar));
    let nar_file = format!("nar/{hash}.nar");
    std::fs::write(cache.join(&nar_file), &nar).unwrap();

    let base = |p: &str| p.trim_start_matches("/nix/store/").to_owned();
    let refs: Vec<String> = references.iter().map(|r| base(r)).collect();
    let narinfo = format!(
        "StorePath: {store_path}\nURL: {nar_file}\nCompression: none\nFileHash: \
         sha256:{hash}\nFileSize: {size}\nNarHash: sha256:{hash}\nNarSize: {size}\nReferences: \
         {refs}\n",
        size = nar.len(),
        refs = refs.join(" "),
    );
    let hash_part = &base(store_path)[..32];
    std::fs::write(cache.join(format!("{hash_part}.narinfo")), narinfo).unwrap();
}
