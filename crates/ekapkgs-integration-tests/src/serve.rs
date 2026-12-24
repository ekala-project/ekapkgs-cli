//! An `ekapkgs-serve` process for client tests.

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use tempfile::TempDir;

use crate::cargo_bin;

/// `ekapkgs-serve` with the filesystem backend, killed on drop.
pub struct Serve {
    child: Child,
    port: u16,
    _dir: TempDir,
    _cache: Option<TempDir>,
}

impl Serve {
    /// Serve the binary cache at `cache_dir` (a `nix copy --to file://`
    /// layout), signing with the nix secret key in `key_file`.
    pub fn filesystem(cache_dir: &Path, key_file: &Path) -> Self {
        let dir = TempDir::new().expect("create server dir");
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                r#"
[server]
bind = "127.0.0.1:0"

[storage]
backend = "filesystem"
path = "{}"

[signing]
secret_key_file = "{}"
"#,
                cache_dir.display(),
                key_file.display(),
            ),
        )
        .unwrap();

        let port_file = dir.path().join("port");
        let child = Command::new(cargo_bin("ekapkgs-serve"))
            .arg("--config")
            .arg(&config_path)
            .args(["--bind", "127.0.0.1:0"])
            .env("EKAPKGS_PORT_FILE", &port_file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start ekapkgs-serve");
        let port = wait_for_port(&port_file);
        Self {
            child,
            port,
            _dir: dir,
            _cache: None,
        }
    }

    /// Serve an empty cache in a new temporary directory, with a new key.
    pub fn empty() -> Self {
        let dir = TempDir::new().expect("create cache dir");
        std::fs::create_dir_all(dir.path().join("nar")).unwrap();
        let key = dir.path().join("key.sec");
        write_secret_key(&key, "ekapkgs-test-1");
        let mut serve = Self::filesystem(dir.path(), &key);
        serve._cache = Some(dir);
        serve
    }

    /// The server's base URL.
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// A client `config.toml` whose only cache is this server.
    pub fn client_config(&self) -> String {
        format!(
            "[[caches]]\nname = \"test\"\nurl = \"{}\"\nprotocol = \"grpc\"\n",
            self.url()
        )
    }
}

impl Drop for Serve {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Write a new nix secret signing key (`name:base64(secret ++ public)`).
pub fn write_secret_key(path: &Path, name: &str) {
    let secret = ed25519_dalek::SigningKey::generate(&mut rand::rngs::OsRng);
    let mut bytes = secret.to_bytes().to_vec();
    bytes.extend_from_slice(secret.verifying_key().as_bytes());
    let encoded = data_encoding::BASE64.encode(&bytes);
    std::fs::write(path, format!("{name}:{encoded}\n")).unwrap();
}

/// Wait for the server to write the port it bound to `port_file`.
fn wait_for_port(port_file: &Path) -> u16 {
    for _ in 0..200 {
        if let Some(port) = std::fs::read_to_string(port_file)
            .ok()
            .and_then(|s| s.trim().parse::<u16>().ok())
            .filter(|&p| p > 0)
        {
            return port;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!(
        "ekapkgs-serve did not write {} within 10 seconds",
        port_file.display()
    );
}
