//! Integration tests for ekapkgs-cli.
//!
//! These tests build and run the actual server binary, then exercise the HTTP
//! endpoints. They require `cargo build` to have been run first (or they build
//! inline via `cargo_bin`).

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

use tempfile::TempDir;

// Valid 32-character nix base32 hashes for integration tests.
// Nix base32 alphabet: 0123456789abcdfghijklmnpqrsvwxyz (no e, o, t, u).
const HASH_ABC: &str = "abc123abc123abc123abc123abc123ab";
const HASH_MISS: &str = "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzz00";
const HASH_MULTI1: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaa00011";
const HASH_MULTI2: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaa00022";
const HASH_CHK: &str = "ccccccccccccccccccccccccccccc111";
const HASH_AUTH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaa11111";
const HASH_CAS: &str = "cacacacacacacacacacacacacacacaca";
const HASH_DEP: &str = "dddddddddddddddddddddddddddddd01";
const HASH_PKG: &str = "pppppppppppppppppppppppppppppp22";
const HASH_BIG: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbb111";
const HASH_OLD: &str = "00000000000000000000000000000111";
const HASH_NEW: &str = "11111111111111111111111111111222";
const HASH_DOLD: &str = "dddddddddddddddddddddddddddddd12";
const HASH_DNEW: &str = "dddddddddddddddddddddddddddddd22";
const HASH_SOLD: &str = "ssssssssssssssssssssssssssssss11";
const HASH_SNEW: &str = "ssssssssssssssssssssssssssssss22";
const HASH_DIR: &str = "dididididididididididididididi11";
const HASH_DUP1: &str = "d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1";
const HASH_DUP2: &str = "d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2";
const HASH_NEG: &str = "nnnnnnnnnnnnnnnnnnnnnnnnnnnnnn11";
const HASH_CNEG1: &str = "c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1";
const HASH_CNEG2: &str = "c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2";
const HASH_MET: &str = "mmmmmmmmmmmmmmmmmmmmmmmmmmmmm222";
const HASH_SDIR: &str = "sdsdsdsdsdsdsdsdsdsdsdsdsdsdsdsd";
const HASH_NOCA: &str = "n0n0n0n0n0n0n0n0n0n0n0n0n0n0n0n0";
const HASH_CASTST: &str = "dddddddddddddddddddddddddddddd11";
const HASH_EXISTS: &str = "11111111111111111111111111111111";
const HASH_PUSH: &str = "pppppppppppppppppppppppppppppppp";
const HASH_BLOOM: &str = "b100b100b100b100b100b100b100b100";
const HASH_PNEG1: &str = "p1p1p1p1p1p1p1p1p1p1p1p1p1p1p1p1";
const HASH_PNEG2: &str = "p2p2p2p2p2p2p2p2p2p2p2p2p2p2p2p2";
const HASH_NEST: &str = "n3n3n3n3n3n3n3n3n3n3n3n3n3n3n3n3";

/// Find the built binary in the target directory.
fn cargo_bin(name: &str) -> PathBuf {
    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.pop(); // crates/
    path.pop(); // project root
    path.push("target");
    path.push("debug");
    path.push(name);
    path
}

/// Hex sha256 of a NAR, for narinfos pushed to the castore (which checks
/// `NarHash` and `NarSize` against the NAR it stores).
fn nar_sha256_hex(nar: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(nar)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Wait for the server to write its actual port to a file, then return it.
/// The server binds to port 0 and writes the real port to `EKAPKGS_PORT_FILE`.
/// This avoids the TOCTOU race of `find_free_port()`.
fn wait_for_port(port_file: &std::path::Path) -> u16 {
    for _ in 0..100 {
        if let Ok(contents) = std::fs::read_to_string(port_file) {
            if let Ok(port) = contents.trim().parse::<u16>() {
                if port > 0 {
                    return port;
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    panic!(
        "Server did not write port to {} within 10 seconds",
        port_file.display()
    );
}

/// Set up a filesystem cache directory with a signing key and start the server.
struct TestServer {
    child: Child,
    port: u16,
    cache_dir: TempDir,
    _token_dir: TempDir,
    _signing_key_dir: TempDir,
}

impl TestServer {
    fn start() -> Self {
        Self::start_with_tokens(&[])
    }

    fn start_with_tokens(token_names: &[&str]) -> Self {
        let cache_dir = TempDir::new().expect("create cache dir");
        let signing_key_dir = TempDir::new().expect("create key dir");
        let token_dir = TempDir::new().expect("create token dir");

        // Create nar/ subdirectory.
        std::fs::create_dir_all(cache_dir.path().join("nar")).unwrap();

        // Generate a signing key in nix format: name:base64(secret+public).
        let secret = ed25519_dalek::SigningKey::generate(&mut rand::rngs::OsRng);
        let public = secret.verifying_key();
        let mut key_bytes = Vec::new();
        key_bytes.extend_from_slice(secret.as_bytes());
        key_bytes.extend_from_slice(public.as_bytes());
        let key_b64 = data_encoding::BASE64.encode(&key_bytes);
        let key_path = signing_key_dir.path().join("cache-key.sec");
        std::fs::write(&key_path, format!("test-cache-1:{key_b64}\n")).unwrap();

        // Create tokens if requested.
        let mut write_tokens = Vec::new();
        if !token_names.is_empty() {
            let token_store_path = token_dir.path().join("tokens.json");

            // Build a tokens.json manually.
            let mut tokens = Vec::new();
            for name in token_names {
                let token = format!("test_token_{name}");
                write_tokens.push(token.clone());
                tokens.push(serde_json::json!({
                    "name": name,
                    "token": token,
                    "permissions": { "read": true, "write": true },
                    "created_at": 0
                }));
            }
            let store = serde_json::json!({ "tokens": tokens });
            std::fs::write(&token_store_path, store.to_string()).unwrap();

            // Also write a config.toml that points to this token store.
            // The server looks for tokens.json next to the config file.
        }

        // Write a config file.
        let config_path = token_dir.path().join("config.toml");
        let mut config = format!(
            r#"
[server]
bind = "127.0.0.1:0"

[storage]
backend = "filesystem"
path = "{}"

[signing]
secret_key_file = "{}"
"#,
            cache_dir.path().display(),
            key_path.display(),
        );

        if !write_tokens.is_empty() {
            config.push_str("\n[auth]\n");
            let tokens_str: Vec<String> = write_tokens.iter().map(|t| format!("\"{t}\"")).collect();
            config.push_str(&format!("write_tokens = [{}]\n", tokens_str.join(", ")));
        }

        std::fs::write(&config_path, &config).unwrap();

        let port_file = token_dir.path().join("port");
        let bin = cargo_bin("ekapkgs-serve");
        let child = Command::new(&bin)
            .args(["--config", config_path.to_str().unwrap()])
            .args(["--bind", "127.0.0.1:0"])
            .env("EKAPKGS_PORT_FILE", &port_file)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| {
                panic!(
                    "Failed to start server binary at {}: {e}\nRun `cargo build` first.",
                    bin.display()
                )
            });

        let port = wait_for_port(&port_file);

        Self {
            child,
            port,
            cache_dir,
            _token_dir: token_dir,
            _signing_key_dir: signing_key_dir,
        }
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn start_castore() -> Self {
        Self::start_castore_with_tokens(&[])
    }

    fn start_castore_with_tokens(token_names: &[&str]) -> Self {
        Self::start_castore_with_server_config(token_names, "")
    }

    /// Start a castore server with `server_config` added to its `[server]`
    /// section.
    fn start_castore_with_server_config(token_names: &[&str], server_config: &str) -> Self {
        Self::start_castore_with_config(token_names, server_config, "")
    }

    /// Start a castore server with `server_config` added to its `[server]`
    /// section and `extra_config` appended after `[storage]` (e.g. a
    /// `[storage.gc]` table).
    fn start_castore_with_config(
        token_names: &[&str],
        server_config: &str,
        extra_config: &str,
    ) -> Self {
        let cache_dir = TempDir::new().expect("create cache dir");
        let signing_key_dir = TempDir::new().expect("create key dir");
        let token_dir = TempDir::new().expect("create token dir");

        // Generate a signing key in nix format: name:base64(secret+public).
        let secret = ed25519_dalek::SigningKey::generate(&mut rand::rngs::OsRng);
        let public = secret.verifying_key();
        let mut key_bytes = Vec::new();
        key_bytes.extend_from_slice(secret.as_bytes());
        key_bytes.extend_from_slice(public.as_bytes());
        let key_b64 = data_encoding::BASE64.encode(&key_bytes);
        let key_path = signing_key_dir.path().join("cache-key.sec");
        std::fs::write(&key_path, format!("test-cache-1:{key_b64}\n")).unwrap();

        // Create tokens if requested.
        let mut write_tokens = Vec::new();
        for name in token_names {
            write_tokens.push(format!("test_token_{name}"));
        }

        // Write a config file with castore backend.
        let config_path = token_dir.path().join("config.toml");
        let mut config = format!(
            r#"
[server]
bind = "127.0.0.1:0"
{server_config}

[storage]
backend = "castore"
path = "{}"

[signing]
secret_key_file = "{}"
"#,
            cache_dir.path().display(),
            key_path.display(),
        );
        config.push_str(extra_config);

        if !write_tokens.is_empty() {
            config.push_str("\n[auth]\n");
            let tokens_str: Vec<String> = write_tokens.iter().map(|t| format!("\"{t}\"")).collect();
            config.push_str(&format!("write_tokens = [{}]\n", tokens_str.join(", ")));
        }

        std::fs::write(&config_path, &config).unwrap();

        let port_file = token_dir.path().join("port");
        let bin = cargo_bin("ekapkgs-serve");
        let child = Command::new(&bin)
            .args(["--config", config_path.to_str().unwrap()])
            .args(["--bind", "127.0.0.1:0"])
            .env("EKAPKGS_PORT_FILE", &port_file)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| {
                panic!(
                    "Failed to start server binary at {}: {e}\nRun `cargo build` first.",
                    bin.display()
                )
            });

        let port = wait_for_port(&port_file);

        Self {
            child,
            port,
            cache_dir,
            _token_dir: token_dir,
            _signing_key_dir: signing_key_dir,
        }
    }

    /// Stop the server and return what it logged.
    fn stop_and_read_log(&mut self) -> String {
        use std::io::Read;

        let _ = self.child.kill();
        let _ = self.child.wait();
        // The log and panics both go to stderr; read stdout too in case.
        let mut log = String::new();
        if let Some(mut stdout) = self.child.stdout.take() {
            let _ = stdout.read_to_string(&mut log);
        }
        if let Some(mut stderr) = self.child.stderr.take() {
            let _ = stderr.read_to_string(&mut log);
        }
        log
    }

    fn write_narinfo(&self, hash: &str, narinfo: &str) {
        let path = self.cache_dir.path().join(format!("{hash}.narinfo"));
        std::fs::write(path, narinfo).unwrap();
    }

    fn write_nar(&self, filename: &str, data: &[u8]) {
        let path = self.cache_dir.path().join("nar").join(filename);
        std::fs::write(path, data).unwrap();
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ===== Tests =====

#[tokio::test]
async fn test_nix_cache_info() {
    let server = TestServer::start();
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{}/nix-cache-info", server.base_url()))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(body.contains("StoreDir: /nix/store"));
    assert!(body.contains("WantMassQuery: 1"));
}

#[tokio::test]
async fn test_narinfo_get_existing() {
    let server = TestServer::start();

    // Write a narinfo directly to the cache.
    // Hash must be exactly 32 chars of nix base32 (no e,o,t,u).
    let hash = "0123456789abcdfghijklmnpqrsvwxyz";
    server.write_narinfo(
        hash,
        &format!(
            "StorePath: /nix/store/{hash}-hello-1.0\nURL: nar/{hash}.nar\nCompression: \
             none\nNarHash: sha256:deadbeef\nNarSize: 100\n"
        ),
    );

    let client = reqwest::Client::new();
    let resp = client
        .get(format!("{}/{hash}.narinfo", server.base_url()))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(body.contains(&format!("StorePath: /nix/store/{hash}-hello-1.0")));
    assert!(body.contains("NarHash: sha256:deadbeef"));
    // Should have been re-signed by the server.
    assert!(body.contains("Sig: test-cache-1:"));
}

#[tokio::test]
async fn test_narinfo_get_missing() {
    let server = TestServer::start();
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{}/{HASH_MISS}.narinfo", server.base_url()))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 404);
}

#[tokio::test]
async fn test_nar_get() {
    let server = TestServer::start();

    let nar_data = b"fake-nar-content-for-testing";
    server.write_nar(&format!("{HASH_ABC}.nar"), nar_data);

    let client = reqwest::Client::new();
    let resp = client
        .get(format!("{}/nar/{HASH_ABC}.nar", server.base_url()))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    let body = resp.bytes().await.unwrap();
    assert_eq!(body.as_ref(), nar_data);
}

#[tokio::test]
async fn test_nar_get_missing() {
    let server = TestServer::start();
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{}/nar/{HASH_MISS}.nar", server.base_url()))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 404);
}

#[tokio::test]
async fn test_push_narinfo_requires_auth() {
    let server = TestServer::start_with_tokens(&["ci"]);
    let client = reqwest::Client::new();
    let hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaabb";

    let narinfo = format!(
        "StorePath: /nix/store/{hash}-pkg-1.0\nURL: nar/{hash}.nar\nCompression: none\nNarHash: \
         sha256:aabbccdd\nNarSize: 200\n"
    );

    // Without token — should fail.
    let resp = client
        .put(format!("{}/{hash}.narinfo", server.base_url()))
        .body(narinfo.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);

    // With wrong token — should fail.
    let resp = client
        .put(format!("{}/{hash}.narinfo", server.base_url()))
        .header("Authorization", "Bearer wrong_token")
        .body(narinfo.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);

    // With correct token — should succeed.
    let resp = client
        .put(format!("{}/{hash}.narinfo", server.base_url()))
        .header("Authorization", "Bearer test_token_ci")
        .body(narinfo)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // Verify it's now readable.
    let resp = client
        .get(format!("{}/{hash}.narinfo", server.base_url()))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(body.contains(&format!("StorePath: /nix/store/{hash}-pkg-1.0")));
}

#[tokio::test]
async fn test_push_nar_and_narinfo_e2e() {
    let server = TestServer::start_with_tokens(&["writer"]);
    let client = reqwest::Client::new();
    let base = server.base_url();
    let hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa11";

    let nar_data = b"test-nar-binary-content";
    let narinfo = format!(
        "StorePath: /nix/store/{hash}-test-1.0\nURL: nar/{hash}.nar\nCompression: none\nNarHash: \
         sha256:112233\nNarSize: 50\nReferences: {hash}-test-1.0\n"
    );

    // Push NAR.
    let resp = client
        .put(format!("{base}/nar/{hash}.nar"))
        .header("Authorization", "Bearer test_token_writer")
        .body(nar_data.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // Push narinfo.
    let resp = client
        .put(format!("{base}/{hash}.narinfo"))
        .header("Authorization", "Bearer test_token_writer")
        .body(narinfo)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // Verify both are readable.
    let resp = client
        .get(format!("{base}/{hash}.narinfo"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(body.contains("NarHash: sha256:112233"));
    assert!(body.contains("Sig: test-cache-1:"));

    let resp = client
        .get(format!("{base}/nar/{hash}.nar"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.bytes().await.unwrap().as_ref(), nar_data);
}

#[tokio::test]
async fn test_push_rejected_without_auth_config() {
    // Server with no tokens configured — push should be rejected.
    let server = TestServer::start();
    let client = reqwest::Client::new();

    let resp = client
        .put(format!("{}/{HASH_PUSH}.narinfo", server.base_url()))
        .body(format!(
            "StorePath: /nix/store/{HASH_PUSH}-x-1.0\nURL: nar/{HASH_PUSH}.nar\nNarHash: \
             sha256:a\nNarSize: 1\n"
        ))
        .send()
        .await
        .unwrap();

    // Should be 403 (push not enabled) since no tokens are configured.
    assert_eq!(resp.status(), 403);
}

#[tokio::test]
async fn test_head_narinfo() {
    let server = TestServer::start();
    let hash = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbb11";
    let missing = "cccccccccccccccccccccccccccccc22";
    server.write_narinfo(
        hash,
        &format!(
            "StorePath: /nix/store/{hash}-pkg-1.0\nURL: nar/{hash}.nar\nNarHash: \
             sha256:aabb\nNarSize: 10\n"
        ),
    );

    let client = reqwest::Client::new();

    // HEAD existing — 200.
    let resp = client
        .head(format!("{}/{hash}.narinfo", server.base_url()))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // HEAD missing — 404.
    let resp = client
        .head(format!("{}/{missing}.narinfo", server.base_url()))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
}

#[tokio::test]
async fn test_multiple_tokens() {
    let server = TestServer::start_with_tokens(&["alice", "bob"]);
    let client = reqwest::Client::new();

    let narinfo = format!(
        "StorePath: /nix/store/{HASH_MULTI1}-pkg-1.0\nURL: nar/{HASH_MULTI1}.nar\nNarHash: \
         sha256:ff\nNarSize: 1\n"
    );

    // Alice's token works.
    let resp = client
        .put(format!("{}/{HASH_MULTI1}.narinfo", server.base_url()))
        .header("Authorization", "Bearer test_token_alice")
        .body(narinfo)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // Bob's token also works.
    let narinfo_bob = format!(
        "StorePath: /nix/store/{HASH_MULTI2}-pkg-1.0\nURL: nar/{HASH_MULTI2}.nar\nNarHash: \
         sha256:ff\nNarSize: 1\n"
    );
    let resp = client
        .put(format!("{}/{HASH_MULTI2}.narinfo", server.base_url()))
        .header("Authorization", "Bearer test_token_bob")
        .body(narinfo_bob)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
}

// ===== CAS integration tests =====

/// Build a minimal valid NAR for testing (single regular file).
fn build_test_nar(content: &[u8]) -> Vec<u8> {
    // NAR format: str("nix-archive-1") str("(") str("type") str("regular")
    //             str("contents") str(data) str(")")
    let mut buf = Vec::new();
    nar_write_str(&mut buf, "nix-archive-1");
    nar_write_str(&mut buf, "(");
    nar_write_str(&mut buf, "type");
    nar_write_str(&mut buf, "regular");
    nar_write_str(&mut buf, "contents");
    nar_write_bytes(&mut buf, content);
    nar_write_str(&mut buf, ")");
    buf
}

fn nar_write_str(buf: &mut Vec<u8>, s: &str) {
    nar_write_bytes(buf, s.as_bytes());
}

fn nar_write_bytes(buf: &mut Vec<u8>, data: &[u8]) {
    let len = data.len() as u64;
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(data);
    let pad = (8 - (data.len() % 8)) % 8;
    buf.extend(std::iter::repeat_n(0u8, pad));
}

#[tokio::test]
async fn test_castore_nix_cache_info() {
    let server = TestServer::start_castore();
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{}/nix-cache-info", server.base_url()))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(body.contains("StoreDir: /nix/store"));
}

#[tokio::test]
async fn test_castore_push_pull_nar_e2e() {
    let server = TestServer::start_castore_with_tokens(&["writer"]);
    let client = reqwest::Client::new();
    let base = server.base_url();
    let hash = HASH_CASTST;

    let nar_data = build_test_nar(b"hello from castore test");

    // Push NAR.
    let resp = client
        .put(format!("{base}/nar/{hash}.nar"))
        .header("Authorization", "Bearer test_token_writer")
        .body(nar_data.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // Push narinfo. The castore checks it against the NAR it already has.
    let nar_hash = nar_sha256_hex(&nar_data);
    let narinfo = format!(
        "StorePath: /nix/store/{hash}-test-1.0\nURL: nar/{hash}.nar\nCompression: none\nNarHash: \
         sha256:{nar_hash}\nNarSize: {}\nReferences: {hash}-test-1.0\n",
        nar_data.len()
    );
    let resp = client
        .put(format!("{base}/{hash}.narinfo"))
        .header("Authorization", "Bearer test_token_writer")
        .body(narinfo)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // Read narinfo back.
    let resp = client
        .get(format!("{base}/{hash}.narinfo"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(body.contains(&format!("StorePath: /nix/store/{hash}-test-1.0")));
    assert!(body.contains(&format!("NarHash: sha256:{nar_hash}")));
    // Should be re-signed by the server.
    assert!(body.contains("Sig: test-cache-1:"));

    // Read NAR back (reconstructed from CAS chunks).
    let resp = client
        .get(format!("{base}/nar/{hash}.nar"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let retrieved_nar = resp.bytes().await.unwrap();
    assert_eq!(retrieved_nar.as_ref(), nar_data.as_slice());
}

#[tokio::test]
async fn test_castore_narinfo_missing() {
    let server = TestServer::start_castore();
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{}/{HASH_MISS}.narinfo", server.base_url()))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
}

#[tokio::test]
async fn test_castore_nar_missing() {
    let server = TestServer::start_castore();
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{}/nar/{HASH_MISS}.nar", server.base_url()))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
}

#[tokio::test]
async fn test_castore_chunk_endpoint() {
    let server = TestServer::start_castore_with_tokens(&["writer"]);
    let client = reqwest::Client::new();
    let base = server.base_url();

    // Push a NAR to populate chunks.
    let nar_data = build_test_nar(b"chunk endpoint test data");
    let nar_hash = nar_sha256_hex(&nar_data);
    let nar_size = nar_data.len();
    let resp = client
        .put(format!("{base}/nar/{HASH_CHK}.nar"))
        .header("Authorization", "Bearer test_token_writer")
        .body(nar_data)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // Push narinfo.
    let narinfo = format!(
        "StorePath: /nix/store/{HASH_CHK}-test-1.0\nURL: nar/{HASH_CHK}.nar\nCompression: \
         none\nNarHash: sha256:{nar_hash}\nNarSize: {nar_size}\n"
    );
    let resp = client
        .put(format!("{base}/{HASH_CHK}.narinfo"))
        .header("Authorization", "Bearer test_token_writer")
        .body(narinfo)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // Compute the blake3 hash of the file content to find its chunk.
    let content = b"chunk endpoint test data";
    let hash = blake3::hash(content);
    let hex: String = hash.as_bytes().iter().map(|b| format!("{b:02x}")).collect();

    // GET the chunk.
    let resp = client
        .get(format!("{base}/cas/chunk/{hex}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let chunk_data = resp.bytes().await.unwrap();
    assert_eq!(chunk_data.as_ref(), content);
}

#[tokio::test]
async fn test_castore_chunk_not_found() {
    let server = TestServer::start_castore();
    let client = reqwest::Client::new();

    // Request a non-existent chunk.
    let fake_hex = "00".repeat(32);
    let resp = client
        .get(format!("{}/cas/chunk/{fake_hex}", server.base_url()))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
}

#[tokio::test]
async fn test_castore_push_requires_auth() {
    let server = TestServer::start_castore_with_tokens(&["ci"]);
    let client = reqwest::Client::new();
    let base = server.base_url();

    let nar_data = build_test_nar(b"auth test");

    // Without token — should fail.
    let resp = client
        .put(format!("{base}/nar/{HASH_AUTH}.nar"))
        .body(nar_data.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);

    // With correct token — should succeed.
    let resp = client
        .put(format!("{base}/nar/{HASH_AUTH}.nar"))
        .header("Authorization", "Bearer test_token_ci")
        .body(nar_data)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
}

// ===== gRPC StreamNars tests =====

#[tokio::test]
async fn test_stream_nars_basic() {
    let server = TestServer::start();
    let base = server.base_url();

    // Populate two NARs in the cache: dep first, then pkg that references it.
    let nar_a = b"nar-data-for-dep-aaa";
    let nar_b = b"nar-data-for-pkg-bbb";

    server.write_narinfo(
        HASH_DEP,
        &format!(
            "StorePath: /nix/store/{HASH_DEP}-dep-1.0\nURL: nar/{HASH_DEP}.nar\nCompression: \
             none\nNarHash: sha256:aa11\nNarSize: 20\n"
        ),
    );
    server.write_nar(&format!("{HASH_DEP}.nar"), nar_a);

    server.write_narinfo(
        HASH_PKG,
        &format!(
            "StorePath: /nix/store/{HASH_PKG}-pkg-1.0\nURL: nar/{HASH_PKG}.nar\nCompression: \
             none\nNarHash: sha256:bb22\nNarSize: 20\nReferences: {HASH_DEP}-dep-1.0\n"
        ),
    );
    server.write_nar(&format!("{HASH_PKG}.nar"), nar_b);

    // Connect gRPC and stream both NARs.
    use ekapkgs_protocol::ekapkgs::v1::StreamNarsRequest;
    use ekapkgs_protocol::ekapkgs::v1::cache_service_client::CacheServiceClient;

    let mut client = CacheServiceClient::connect(base.clone()).await.unwrap();
    let request = tonic::Request::new(StreamNarsRequest {
        path_hashes: vec![HASH_DEP.to_owned(), HASH_PKG.to_owned()],
    });
    let mut stream = client.stream_nars(request).await.unwrap().into_inner();

    // Collect all chunks.
    let mut received: std::collections::HashMap<String, Vec<u8>> = std::collections::HashMap::new();
    let mut last_seen: std::collections::HashMap<String, bool> = std::collections::HashMap::new();

    while let Some(chunk) = stream.message().await.unwrap() {
        received
            .entry(chunk.path_hash.clone())
            .or_default()
            .extend_from_slice(&chunk.data);
        if chunk.last {
            last_seen.insert(chunk.path_hash.clone(), true);
        }
    }

    // Verify we got both paths with correct data.
    assert_eq!(received.get(HASH_DEP).unwrap().as_slice(), nar_a);
    assert_eq!(received.get(HASH_PKG).unwrap().as_slice(), nar_b);
    assert!(last_seen.get(HASH_DEP).copied().unwrap_or(false));
    assert!(last_seen.get(HASH_PKG).copied().unwrap_or(false));
}

#[tokio::test]
async fn test_stream_nars_missing_path() {
    let server = TestServer::start();
    let base = server.base_url();

    // Populate one NAR.
    server.write_narinfo(
        HASH_EXISTS,
        &format!(
            "StorePath: /nix/store/{HASH_EXISTS}-pkg-1.0\nURL: \
             nar/{HASH_EXISTS}.nar\nCompression: none\nNarHash: sha256:ee11\nNarSize: 10\n"
        ),
    );
    server.write_nar(&format!("{HASH_EXISTS}.nar"), b"nar-exists");

    use ekapkgs_protocol::ekapkgs::v1::StreamNarsRequest;
    use ekapkgs_protocol::ekapkgs::v1::cache_service_client::CacheServiceClient;

    let mut client = CacheServiceClient::connect(base.clone()).await.unwrap();
    let request = tonic::Request::new(StreamNarsRequest {
        path_hashes: vec![HASH_MISS.to_owned(), HASH_EXISTS.to_owned()],
    });
    let mut stream = client.stream_nars(request).await.unwrap().into_inner();

    // Should skip the missing path and deliver the existing one.
    let mut received: std::collections::HashMap<String, Vec<u8>> = std::collections::HashMap::new();

    while let Some(chunk) = stream.message().await.unwrap() {
        received
            .entry(chunk.path_hash.clone())
            .or_default()
            .extend_from_slice(&chunk.data);
    }

    assert!(!received.contains_key(HASH_MISS));
    assert_eq!(received.get(HASH_EXISTS).unwrap().as_slice(), b"nar-exists");
}

#[tokio::test]
async fn test_stream_nars_castore() {
    let server = TestServer::start_castore_with_tokens(&["writer"]);
    let base = server.base_url();
    let client = reqwest::Client::new();

    // Push a NAR via HTTP (castore backend decomposes it into chunks).
    let nar_data = build_test_nar(b"streamed from castore");
    let resp = client
        .put(format!("{base}/nar/{HASH_CAS}.nar"))
        .header("Authorization", "Bearer test_token_writer")
        .body(nar_data.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    let narinfo = format!(
        "StorePath: /nix/store/{HASH_CAS}-test-1.0\nURL: nar/{HASH_CAS}.nar\nCompression: \
         none\nNarHash: sha256:{}\nNarSize: {}\n",
        nar_sha256_hex(&nar_data),
        nar_data.len()
    );
    let resp = client
        .put(format!("{base}/{HASH_CAS}.narinfo"))
        .header("Authorization", "Bearer test_token_writer")
        .body(narinfo)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // Now stream it back via gRPC.
    use ekapkgs_protocol::ekapkgs::v1::StreamNarsRequest;
    use ekapkgs_protocol::ekapkgs::v1::cache_service_client::CacheServiceClient;

    let mut grpc_client = CacheServiceClient::connect(base.clone()).await.unwrap();
    let request = tonic::Request::new(StreamNarsRequest {
        path_hashes: vec![HASH_CAS.to_owned()],
    });
    let mut stream = grpc_client.stream_nars(request).await.unwrap().into_inner();

    let mut received = Vec::new();
    while let Some(chunk) = stream.message().await.unwrap() {
        assert_eq!(chunk.path_hash, HASH_CAS);
        received.extend_from_slice(&chunk.data);
    }

    // The NAR reconstructed from CAS should match the original.
    assert_eq!(received, nar_data);
}

#[tokio::test]
async fn test_stream_nars_file_size_on_first_chunk() {
    let server = TestServer::start();
    let base = server.base_url();

    let nar_data = vec![0xABu8; 200_000]; // > 64 KiB so multiple chunks
    server.write_narinfo(
        HASH_BIG,
        &format!(
            "StorePath: /nix/store/{HASH_BIG}-big-1.0\nURL: nar/{HASH_BIG}.nar\nCompression: \
             none\nNarHash: sha256:bbig\nNarSize: 200000\n"
        ),
    );
    server.write_nar(&format!("{HASH_BIG}.nar"), &nar_data);

    use ekapkgs_protocol::ekapkgs::v1::StreamNarsRequest;
    use ekapkgs_protocol::ekapkgs::v1::cache_service_client::CacheServiceClient;

    let mut client = CacheServiceClient::connect(base.clone()).await.unwrap();
    let request = tonic::Request::new(StreamNarsRequest {
        path_hashes: vec![HASH_BIG.to_owned()],
    });
    let mut stream = client.stream_nars(request).await.unwrap().into_inner();

    let mut chunks_received = 0u32;
    let mut total_bytes = 0usize;
    let mut first_file_size = 0u64;

    while let Some(chunk) = stream.message().await.unwrap() {
        if chunks_received == 0 {
            first_file_size = chunk.file_size;
        } else {
            // file_size should be 0 on subsequent chunks.
            assert_eq!(chunk.file_size, 0);
        }
        total_bytes += chunk.data.len();
        chunks_received += 1;
    }

    assert!(chunks_received > 1, "should have multiple chunks");
    assert_eq!(first_file_size, 200_000);
    assert_eq!(total_bytes, 200_000);
}

// ===== Metrics tests =====

#[tokio::test]
async fn test_metrics_endpoint() {
    let server = TestServer::start();
    let client = reqwest::Client::new();
    let hash = "fffffffffffffffffffffffffffffff0";
    let miss = "fffffffffffffffffffffffffffffff1";

    // Write a narinfo and fetch it to generate some metrics.
    server.write_narinfo(
        hash,
        &format!(
            "StorePath: /nix/store/{hash}-pkg-1.0\nURL: nar/{hash}.nar\nCompression: \
             none\nNarHash: sha256:met1\nNarSize: 10\n"
        ),
    );
    server.write_nar(&format!("{hash}.nar"), b"nar-data");

    // Fetch narinfo to increment counters.
    let resp = client
        .get(format!("{}/{hash}.narinfo", server.base_url()))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // Fetch NAR.
    let resp = client
        .get(format!("{}/nar/{hash}.nar", server.base_url()))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // Fetch a missing narinfo to increment miss counter.
    let _ = client
        .get(format!("{}/{miss}.narinfo", server.base_url()))
        .send()
        .await
        .unwrap();

    // Check metrics endpoint.
    let resp = client
        .get(format!("{}/metrics", server.base_url()))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();

    // Verify expected metrics are present.
    assert!(body.contains("ekapkgs_negotiate_requests_total"));
    assert!(body.contains("ekapkgs_narinfo_requests_total"));
    assert!(body.contains("ekapkgs_nar_downloads_total"));
    assert!(body.contains("ekapkgs_push_narinfo_total"));
    assert!(body.contains("ekapkgs_gc_runs_total"));
    assert!(body.contains("ekapkgs_cache_size_bytes"));

    // Verify counters were incremented.
    assert!(body.contains(r#"ekapkgs_narinfo_requests_total{status="hit"} 1"#));
    assert!(body.contains(r#"ekapkgs_narinfo_requests_total{status="miss"} 1"#));
    assert!(body.contains("ekapkgs_nar_downloads_total 1"));
}

// ===== Delta transfer tests =====

#[tokio::test]
async fn test_delta_negotiate() {
    let server = TestServer::start_with_tokens(&["writer"]);
    let client = reqwest::Client::new();
    let base = server.base_url();

    // Push two versions of the same "package" — they share a pname.
    // Old version:
    let old_nar_data = build_test_nar(b"shared content between versions, old version data here!");
    let resp = client
        .put(format!("{base}/nar/{HASH_OLD}.nar"))
        .header("Authorization", "Bearer test_token_writer")
        .body(old_nar_data.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    let old_narinfo = format!(
        "StorePath: /nix/store/{HASH_OLD}-mypkg-1.0\nURL: nar/{HASH_OLD}.nar\nCompression: \
         none\nNarHash: sha256:0ld1\nNarSize: {}\nFileSize: {}\n",
        old_nar_data.len(),
        old_nar_data.len()
    );
    let resp = client
        .put(format!("{base}/{HASH_OLD}.narinfo"))
        .header("Authorization", "Bearer test_token_writer")
        .body(old_narinfo)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // New version (same pname "mypkg", different hash/version):
    let new_nar_data = build_test_nar(b"shared content between versions, new version data here!");
    let resp = client
        .put(format!("{base}/nar/{HASH_NEW}.nar"))
        .header("Authorization", "Bearer test_token_writer")
        .body(new_nar_data.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    let new_narinfo = format!(
        "StorePath: /nix/store/{HASH_NEW}-mypkg-2.0\nURL: nar/{HASH_NEW}.nar\nCompression: \
         none\nNarHash: sha256:nw22\nNarSize: {}\nFileSize: {}\n",
        new_nar_data.len(),
        new_nar_data.len()
    );
    let resp = client
        .put(format!("{base}/{HASH_NEW}.narinfo"))
        .header("Authorization", "Bearer test_token_writer")
        .body(new_narinfo)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // Negotiate: client has old version, wants new version.
    use ekapkgs_protocol::ekapkgs::v1::cache_service_client::CacheServiceClient;
    use ekapkgs_protocol::ekapkgs::v1::{Compression, NegotiateRequest};

    let mut grpc_client = CacheServiceClient::connect(base.clone()).await.unwrap();
    let request = tonic::Request::new(NegotiateRequest {
        want: vec![HASH_NEW.to_owned()],
        have: vec![HASH_OLD.to_owned()],
        accept_compression: vec![Compression::Zstd as i32],
        trust_roots: Vec::new(),
        supports_cas: false,
        target_hash: String::new(),
        expand_closure: false,
    });
    let response = grpc_client.negotiate(request).await.unwrap().into_inner();

    assert_eq!(response.available.len(), 1);
    let entry = &response.available[0];

    // Should have delta fields populated.
    assert_eq!(entry.delta_base_hash, HASH_OLD);
    assert!(!entry.delta_url.is_empty());
    assert!(entry.delta_size > 0);
    // Delta should be smaller than the full NAR.
    assert!(entry.delta_size < entry.file_size);
}

#[tokio::test]
async fn test_delta_http_download() {
    let server = TestServer::start_with_tokens(&["writer"]);
    let client = reqwest::Client::new();
    let base = server.base_url();

    // Push two versions.
    let old_nar = build_test_nar(b"shared package content - the original version of the pkg");
    let resp = client
        .put(format!("{base}/nar/{HASH_DOLD}.nar"))
        .header("Authorization", "Bearer test_token_writer")
        .body(old_nar.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let resp = client
        .put(format!("{base}/{HASH_DOLD}.narinfo"))
        .header("Authorization", "Bearer test_token_writer")
        .body(format!(
            "StorePath: /nix/store/{HASH_DOLD}-deltapkg-1.0\nURL: \
             nar/{HASH_DOLD}.nar\nCompression: none\nNarHash: sha256:d012\nNarSize: {}\nFileSize: \
             {}\n",
            old_nar.len(),
            old_nar.len()
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    let new_nar = build_test_nar(b"shared package content - the updated version of the pkg");
    let resp = client
        .put(format!("{base}/nar/{HASH_DNEW}.nar"))
        .header("Authorization", "Bearer test_token_writer")
        .body(new_nar.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let resp = client
        .put(format!("{base}/{HASH_DNEW}.narinfo"))
        .header("Authorization", "Bearer test_token_writer")
        .body(format!(
            "StorePath: /nix/store/{HASH_DNEW}-deltapkg-2.0\nURL: \
             nar/{HASH_DNEW}.nar\nCompression: none\nNarHash: sha256:dn22\nNarSize: {}\nFileSize: \
             {}\n",
            new_nar.len(),
            new_nar.len()
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // Negotiate to populate delta cache.
    use ekapkgs_protocol::ekapkgs::v1::cache_service_client::CacheServiceClient;
    use ekapkgs_protocol::ekapkgs::v1::{Compression, NegotiateRequest};

    let mut grpc_client = CacheServiceClient::connect(base.clone()).await.unwrap();
    let request = tonic::Request::new(NegotiateRequest {
        want: vec![HASH_DNEW.to_owned()],
        have: vec![HASH_DOLD.to_owned()],
        accept_compression: vec![Compression::Zstd as i32],
        trust_roots: Vec::new(),
        supports_cas: false,
        target_hash: String::new(),
        expand_closure: false,
    });
    let response = grpc_client.negotiate(request).await.unwrap().into_inner();
    let entry = &response.available[0];
    assert!(!entry.delta_url.is_empty());

    // Download the delta via HTTP.
    let delta_resp = client
        .get(format!("{base}/{}", entry.delta_url))
        .send()
        .await
        .unwrap();
    assert_eq!(delta_resp.status(), 200);
    let delta_bytes = delta_resp.bytes().await.unwrap();

    // Decompress using old NAR as dictionary to reconstruct new NAR.
    use std::io::Read;
    let mut decoder = zstd::Decoder::with_dictionary(&delta_bytes[..], &old_nar).unwrap();
    let mut reconstructed = Vec::new();
    decoder.read_to_end(&mut reconstructed).unwrap();

    assert_eq!(reconstructed, new_nar);
}

#[tokio::test]
async fn test_delta_stream() {
    let server = TestServer::start_with_tokens(&["writer"]);
    let client = reqwest::Client::new();
    let base = server.base_url();

    // Push two versions.
    let old_nar = build_test_nar(b"streaming delta test - base version of the package content!");
    let resp = client
        .put(format!("{base}/nar/{HASH_SOLD}.nar"))
        .header("Authorization", "Bearer test_token_writer")
        .body(old_nar.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let resp = client
        .put(format!("{base}/{HASH_SOLD}.narinfo"))
        .header("Authorization", "Bearer test_token_writer")
        .body(format!(
            "StorePath: /nix/store/{HASH_SOLD}-streampkg-1.0\nURL: \
             nar/{HASH_SOLD}.nar\nCompression: none\nNarHash: sha256:s011\nNarSize: {}\nFileSize: \
             {}\n",
            old_nar.len(),
            old_nar.len()
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    let new_nar = build_test_nar(b"streaming delta test - new! version of the package content!");
    let resp = client
        .put(format!("{base}/nar/{HASH_SNEW}.nar"))
        .header("Authorization", "Bearer test_token_writer")
        .body(new_nar.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let resp = client
        .put(format!("{base}/{HASH_SNEW}.narinfo"))
        .header("Authorization", "Bearer test_token_writer")
        .body(format!(
            "StorePath: /nix/store/{HASH_SNEW}-streampkg-2.0\nURL: \
             nar/{HASH_SNEW}.nar\nCompression: none\nNarHash: sha256:sn22\nNarSize: {}\nFileSize: \
             {}\n",
            new_nar.len(),
            new_nar.len()
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // Negotiate to populate delta cache.
    use ekapkgs_protocol::ekapkgs::v1::cache_service_client::CacheServiceClient;
    use ekapkgs_protocol::ekapkgs::v1::{Compression, NegotiateRequest, StreamNarsRequest};

    let mut grpc_client = CacheServiceClient::connect(base.clone()).await.unwrap();
    let request = tonic::Request::new(NegotiateRequest {
        want: vec![HASH_SNEW.to_owned()],
        have: vec![HASH_SOLD.to_owned()],
        accept_compression: vec![Compression::Zstd as i32],
        trust_roots: Vec::new(),
        supports_cas: false,
        target_hash: String::new(),
        expand_closure: false,
    });
    let response = grpc_client.negotiate(request).await.unwrap().into_inner();
    assert!(!response.available[0].delta_base_hash.is_empty());

    // Stream the NAR — should receive delta bytes.
    let request = tonic::Request::new(StreamNarsRequest {
        path_hashes: vec![HASH_SNEW.to_owned()],
    });
    let mut stream = grpc_client.stream_nars(request).await.unwrap().into_inner();

    let mut received = Vec::new();
    let mut is_delta = false;
    while let Some(chunk) = stream.message().await.unwrap() {
        is_delta = chunk.is_delta;
        received.extend_from_slice(&chunk.data);
    }

    assert!(is_delta, "stream should have sent delta bytes");

    // Decompress using old NAR as dictionary.
    use std::io::Read;
    let mut decoder = zstd::Decoder::with_dictionary(&received[..], &old_nar).unwrap();
    let mut reconstructed = Vec::new();
    decoder.read_to_end(&mut reconstructed).unwrap();

    assert_eq!(reconstructed, new_nar);
}

// ===== CAS advanced integration tests =====

/// Build a NAR containing a directory with multiple files.
fn build_dir_test_nar(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut buf = Vec::new();
    nar_write_str(&mut buf, "nix-archive-1");
    nar_write_str(&mut buf, "(");
    nar_write_str(&mut buf, "type");
    nar_write_str(&mut buf, "directory");

    // Files must be sorted by name for valid NAR.
    let mut sorted_files: Vec<_> = files.to_vec();
    sorted_files.sort_by_key(|(name, _)| *name);

    for (name, content) in &sorted_files {
        nar_write_str(&mut buf, "entry");
        nar_write_str(&mut buf, "(");
        nar_write_str(&mut buf, "name");
        nar_write_str(&mut buf, name);
        nar_write_str(&mut buf, "node");
        nar_write_str(&mut buf, "(");
        nar_write_str(&mut buf, "type");
        nar_write_str(&mut buf, "regular");
        nar_write_str(&mut buf, "contents");
        nar_write_bytes(&mut buf, content);
        nar_write_str(&mut buf, ")");
        nar_write_str(&mut buf, ")");
    }

    nar_write_str(&mut buf, ")");
    buf
}

/// Helper: push a NAR + narinfo to a castore server.
async fn push_nar_to_castore(
    client: &reqwest::Client,
    base: &str,
    hash: &str,
    pname: &str,
    version: &str,
    nar_data: &[u8],
    token: &str,
) {
    let resp = client
        .put(format!("{base}/nar/{hash}.nar"))
        .header("Authorization", format!("Bearer {token}"))
        .body(nar_data.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "NAR upload failed for {hash}");

    let nar_hash = {
        use sha2::Digest;
        let h = sha2::Sha256::digest(nar_data);
        h.iter().map(|b| format!("{b:02x}")).collect::<String>()
    };
    let narinfo = format!(
        "StorePath: /nix/store/{hash}-{pname}-{version}\nURL: nar/{hash}.nar\nCompression: \
         none\nNarHash: sha256:{nar_hash}\nNarSize: {}\nFileSize: {}\nReferences: \
         {hash}-{pname}-{version}\n",
        nar_data.len(),
        nar_data.len()
    );
    let resp = client
        .put(format!("{base}/{hash}.narinfo"))
        .header("Authorization", format!("Bearer {token}"))
        .body(narinfo)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "narinfo upload failed for {hash}");
}

#[tokio::test]
async fn test_castore_directory_nar_roundtrip() {
    let server = TestServer::start_castore_with_tokens(&["writer"]);
    let client = reqwest::Client::new();
    let base = server.base_url();

    let nar_data = build_dir_test_nar(&[
        ("hello.txt", b"Hello, world!"),
        ("script.sh", b"#!/bin/sh\necho hi\n"),
    ]);

    push_nar_to_castore(
        &client,
        &base,
        HASH_DIR,
        "dirpkg",
        "1.0",
        &nar_data,
        "test_token_writer",
    )
    .await;

    // Read NAR back — should be reconstructed from CAS tree.
    let resp = client
        .get(format!("{base}/nar/{HASH_DIR}.nar"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let retrieved = resp.bytes().await.unwrap();
    assert_eq!(retrieved.as_ref(), nar_data.as_slice());
}

#[tokio::test]
async fn test_castore_chunk_dedup_across_paths() {
    let server = TestServer::start_castore_with_tokens(&["writer"]);
    let client = reqwest::Client::new();
    let base = server.base_url();

    // Two NARs with identical file content.
    let shared_content = b"identical content shared across two packages";
    let nar1 = build_test_nar(shared_content);
    let nar2 = build_test_nar(shared_content);

    push_nar_to_castore(
        &client,
        &base,
        HASH_DUP1,
        "pkga",
        "1.0",
        &nar1,
        "test_token_writer",
    )
    .await;
    push_nar_to_castore(
        &client,
        &base,
        HASH_DUP2,
        "pkgb",
        "1.0",
        &nar2,
        "test_token_writer",
    )
    .await;

    // Both should reconstruct correctly.
    let resp1 = client
        .get(format!("{base}/nar/{HASH_DUP1}.nar"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp1.bytes().await.unwrap().as_ref(), nar1.as_slice());

    let resp2 = client
        .get(format!("{base}/nar/{HASH_DUP2}.nar"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp2.bytes().await.unwrap().as_ref(), nar2.as_slice());

    // The chunk for the shared content should exist and be fetchable.
    let hash = blake3::hash(shared_content);
    let hex: String = hash.as_bytes().iter().map(|b| format!("{b:02x}")).collect();
    let resp = client
        .get(format!("{base}/cas/chunk/{hex}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.bytes().await.unwrap().as_ref(), shared_content);
}

#[tokio::test]
async fn test_castore_negotiate_with_cas_support() {
    let server = TestServer::start_castore_with_tokens(&["writer"]);
    let client = reqwest::Client::new();
    let base = server.base_url();

    let nar_data = build_test_nar(b"negotiate cas test content");
    push_nar_to_castore(
        &client,
        &base,
        HASH_NEG,
        "negpkg",
        "1.0",
        &nar_data,
        "test_token_writer",
    )
    .await;

    // Negotiate with supports_cas=true — should return ca_path_mappings.
    use ekapkgs_protocol::ekapkgs::v1::NegotiateRequest;
    use ekapkgs_protocol::ekapkgs::v1::cache_service_client::CacheServiceClient;

    let mut grpc_client = CacheServiceClient::connect(base.clone())
        .await
        .unwrap()
        .max_decoding_message_size(64 * 1024 * 1024);
    let request = tonic::Request::new(NegotiateRequest {
        want: vec![HASH_NEG.to_owned()],
        have: Vec::new(),
        accept_compression: Vec::new(),
        trust_roots: Vec::new(),
        supports_cas: true,
        target_hash: String::new(),
        expand_closure: false,
    });
    let response = grpc_client.negotiate(request).await.unwrap().into_inner();

    assert_eq!(response.available.len(), 1);
    assert_eq!(response.ca_path_mappings.len(), 1);
    assert_eq!(response.ca_path_mappings[0].store_path_hash, HASH_NEG);
    assert!(response.ca_path_mappings[0].root_node.is_some());
}

#[tokio::test]
async fn test_castore_negotiate_chunks_rpc() {
    let server = TestServer::start_castore_with_tokens(&["writer"]);
    let client = reqwest::Client::new();
    let base = server.base_url();

    let nar_data = build_test_nar(b"chunk negotiation test data");
    push_nar_to_castore(
        &client,
        &base,
        HASH_CNEG1,
        "chunkpkg",
        "1.0",
        &nar_data,
        "test_token_writer",
    )
    .await;

    use ekapkgs_protocol::ekapkgs::v1::ChunkNegotiateRequest;
    use ekapkgs_protocol::ekapkgs::v1::cache_service_client::CacheServiceClient;

    let mut grpc_client = CacheServiceClient::connect(base.clone())
        .await
        .unwrap()
        .max_decoding_message_size(64 * 1024 * 1024);
    let request = tonic::Request::new(ChunkNegotiateRequest {
        want: vec![HASH_CNEG1.to_owned()],
        have_chunks: Vec::new(),
        have: Vec::new(),
        have_chunks_bloom: Vec::new(),
        bloom_num_hashes: 0,
    });
    let response = grpc_client
        .negotiate_chunks(request)
        .await
        .unwrap()
        .into_inner();

    assert_eq!(response.path_mappings.len(), 1);
    assert_eq!(response.path_mappings[0].store_path_hash, HASH_CNEG1);
    assert!(response.path_mappings[0].root_node.is_some());
    assert!(!response.missing_chunks.is_empty());
    assert!(response.total_chunk_size > 0);
    assert!(!response.file_chunk_mappings.is_empty());

    for chunk in &response.missing_chunks {
        assert!(chunk.digest.is_some());
        assert!(chunk.size > 0);
        assert!(chunk.url.starts_with("cas/chunk/"));
    }
}

#[tokio::test]
async fn test_castore_negotiate_chunks_with_existing() {
    let server = TestServer::start_castore_with_tokens(&["writer"]);
    let client = reqwest::Client::new();
    let base = server.base_url();

    let content = b"content that client already has cached";
    let nar_data = build_test_nar(content);
    push_nar_to_castore(
        &client,
        &base,
        HASH_CNEG2,
        "cached",
        "1.0",
        &nar_data,
        "test_token_writer",
    )
    .await;

    let chunk_hash = blake3::hash(content);
    let have_digest = ekapkgs_protocol::ekapkgs::v1::B3Digest {
        digest: chunk_hash.as_bytes().to_vec(),
    };

    use ekapkgs_protocol::ekapkgs::v1::ChunkNegotiateRequest;
    use ekapkgs_protocol::ekapkgs::v1::cache_service_client::CacheServiceClient;

    let mut grpc_client = CacheServiceClient::connect(base.clone())
        .await
        .unwrap()
        .max_decoding_message_size(64 * 1024 * 1024);
    let request = tonic::Request::new(ChunkNegotiateRequest {
        want: vec![HASH_CNEG2.to_owned()],
        have_chunks: vec![have_digest],
        have: Vec::new(),
        have_chunks_bloom: Vec::new(),
        bloom_num_hashes: 0,
    });
    let response = grpc_client
        .negotiate_chunks(request)
        .await
        .unwrap()
        .into_inner();

    assert_eq!(response.path_mappings.len(), 1);
    assert!(
        response.missing_chunks.is_empty(),
        "client has all chunks, missing should be empty but got {}",
        response.missing_chunks.len()
    );
    assert_eq!(response.total_chunk_size, 0);
}

#[tokio::test]
async fn test_castore_chunk_upload_with_verification() {
    let server = TestServer::start_castore_with_tokens(&["writer"]);
    let client = reqwest::Client::new();
    let base = server.base_url();

    let chunk_data = b"externally uploaded chunk data";
    let hash = blake3::hash(chunk_data);
    let hex: String = hash.as_bytes().iter().map(|b| format!("{b:02x}")).collect();

    let resp = client
        .put(format!("{base}/cas/chunk/{hex}"))
        .header("Authorization", "Bearer test_token_writer")
        .body(chunk_data.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    let resp = client
        .get(format!("{base}/cas/chunk/{hex}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.bytes().await.unwrap().as_ref(), chunk_data);

    // Idempotent re-upload.
    let resp = client
        .put(format!("{base}/cas/chunk/{hex}"))
        .header("Authorization", "Bearer test_token_writer")
        .body(chunk_data.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
}

#[tokio::test]
async fn test_castore_chunk_upload_digest_mismatch() {
    let server = TestServer::start_castore_with_tokens(&["writer"]);
    let client = reqwest::Client::new();
    let base = server.base_url();

    let chunk_data = b"this data does not match the digest";
    let wrong_hex = "aa".repeat(32);

    let resp = client
        .put(format!("{base}/cas/chunk/{wrong_hex}"))
        .header("Authorization", "Bearer test_token_writer")
        .body(chunk_data.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    let body = resp.text().await.unwrap();
    assert!(body.contains("digest mismatch"));
}

#[tokio::test]
async fn test_castore_negotiate_chunks_unavailable() {
    let server = TestServer::start_castore();

    use ekapkgs_protocol::ekapkgs::v1::ChunkNegotiateRequest;
    use ekapkgs_protocol::ekapkgs::v1::cache_service_client::CacheServiceClient;

    let mut grpc_client = CacheServiceClient::connect(server.base_url())
        .await
        .unwrap()
        .max_decoding_message_size(64 * 1024 * 1024);
    let request = tonic::Request::new(ChunkNegotiateRequest {
        want: vec![HASH_MISS.to_owned()],
        have_chunks: Vec::new(),
        have: Vec::new(),
        have_chunks_bloom: Vec::new(),
        bloom_num_hashes: 0,
    });
    let response = grpc_client
        .negotiate_chunks(request)
        .await
        .unwrap()
        .into_inner();

    assert!(response.path_mappings.is_empty());
    assert_eq!(response.unavailable, vec![HASH_MISS]);
    assert!(response.missing_chunks.is_empty());
}

#[tokio::test]
async fn test_castore_metrics_include_cas() {
    let server = TestServer::start_castore_with_tokens(&["writer"]);
    let client = reqwest::Client::new();
    let base = server.base_url();

    let nar_data = build_test_nar(b"metrics test");
    push_nar_to_castore(
        &client,
        &base,
        HASH_MET,
        "metpkg",
        "1.0",
        &nar_data,
        "test_token_writer",
    )
    .await;

    let resp = client.get(format!("{base}/metrics")).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();

    assert!(
        body.contains("ekapkgs_cas_chunks_total"),
        "missing cas_chunks_total"
    );
    assert!(
        body.contains("ekapkgs_cas_chunks_bytes_total"),
        "missing cas_chunks_bytes_total"
    );
    assert!(
        body.contains("ekapkgs_cas_paths_total"),
        "missing cas_paths_total"
    );
    assert!(
        body.contains("ekapkgs_cas_push_chunks_new"),
        "missing cas_push_chunks_new"
    );
    assert!(
        body.contains("ekapkgs_cas_push_chunks_existing"),
        "missing cas_push_chunks_existing"
    );
}

#[tokio::test]
async fn test_castore_stream_nars_directory() {
    let server = TestServer::start_castore_with_tokens(&["writer"]);
    let client = reqwest::Client::new();
    let base = server.base_url();

    let nar_data = build_dir_test_nar(&[
        ("hello", b"#!/bin/sh\necho hello\n"),
        ("libfoo.so", b"fake shared library data"),
    ]);
    push_nar_to_castore(
        &client,
        &base,
        HASH_SDIR,
        "dirstream",
        "1.0",
        &nar_data,
        "test_token_writer",
    )
    .await;

    use ekapkgs_protocol::ekapkgs::v1::StreamNarsRequest;
    use ekapkgs_protocol::ekapkgs::v1::cache_service_client::CacheServiceClient;

    let mut grpc_client = CacheServiceClient::connect(base.clone()).await.unwrap();
    let request = tonic::Request::new(StreamNarsRequest {
        path_hashes: vec![HASH_SDIR.to_owned()],
    });
    let mut stream = grpc_client.stream_nars(request).await.unwrap().into_inner();

    let mut received = Vec::new();
    while let Some(chunk) = stream.message().await.unwrap() {
        received.extend_from_slice(&chunk.data);
    }

    assert_eq!(received, nar_data);
}

#[tokio::test]
async fn test_castore_negotiate_without_cas_support() {
    let server = TestServer::start_castore_with_tokens(&["writer"]);
    let client = reqwest::Client::new();
    let base = server.base_url();

    let nar_data = build_test_nar(b"no cas flag test");
    push_nar_to_castore(
        &client,
        &base,
        HASH_NOCA,
        "nocaspkg",
        "1.0",
        &nar_data,
        "test_token_writer",
    )
    .await;

    use ekapkgs_protocol::ekapkgs::v1::NegotiateRequest;
    use ekapkgs_protocol::ekapkgs::v1::cache_service_client::CacheServiceClient;

    let mut grpc_client = CacheServiceClient::connect(base.clone())
        .await
        .unwrap()
        .max_decoding_message_size(64 * 1024 * 1024);
    let request = tonic::Request::new(NegotiateRequest {
        want: vec![HASH_NOCA.to_owned()],
        have: Vec::new(),
        accept_compression: Vec::new(),
        trust_roots: Vec::new(),
        supports_cas: false,
        target_hash: String::new(),
        expand_closure: false,
    });
    let response = grpc_client.negotiate(request).await.unwrap().into_inner();

    assert_eq!(response.available.len(), 1);
    assert!(
        response.ca_path_mappings.is_empty(),
        "ca_path_mappings should be empty when supports_cas=false"
    );
}

// ===== New CAS feature integration tests =====

#[tokio::test]
async fn test_castore_negotiate_chunks_with_bloom_filter() {
    let server = TestServer::start_castore_with_tokens(&["writer"]);
    let client = reqwest::Client::new();
    let base = server.base_url();

    let content = b"bloom filter negotiation test data";
    let nar_data = build_test_nar(content);
    push_nar_to_castore(
        &client,
        &base,
        HASH_BLOOM,
        "bloompkg",
        "1.0",
        &nar_data,
        "test_token_writer",
    )
    .await;

    // Build a bloom filter containing the chunk digest.
    let chunk_hash = blake3::hash(content);
    let chunk_digest: [u8; 32] = *chunk_hash.as_bytes();

    use ekapkgs_nix::bloom::BloomFilter;
    let mut bf = BloomFilter::new(100);
    bf.insert(&chunk_digest);
    let bloom_bytes = bf.into_bytes();
    let num_hashes = {
        let bf2 = BloomFilter::new(100);
        bf2.num_hashes()
    };

    use ekapkgs_protocol::ekapkgs::v1::ChunkNegotiateRequest;
    use ekapkgs_protocol::ekapkgs::v1::cache_service_client::CacheServiceClient;

    let mut grpc_client = CacheServiceClient::connect(base.clone())
        .await
        .unwrap()
        .max_decoding_message_size(64 * 1024 * 1024);

    // With bloom filter claiming we have the chunk — missing_chunks should be empty.
    let request = tonic::Request::new(ChunkNegotiateRequest {
        want: vec![HASH_BLOOM.to_owned()],
        have_chunks: Vec::new(),
        have: Vec::new(),
        have_chunks_bloom: bloom_bytes,
        bloom_num_hashes: num_hashes,
    });
    let response = grpc_client
        .negotiate_chunks(request)
        .await
        .unwrap()
        .into_inner();

    assert_eq!(response.path_mappings.len(), 1);
    assert!(
        response.missing_chunks.is_empty(),
        "bloom filter should indicate client has all chunks, but got {} missing",
        response.missing_chunks.len()
    );
    assert_eq!(response.total_chunk_size, 0);

    // With empty bloom filter — should report chunks as missing.
    let empty_bf = BloomFilter::new(100);
    let empty_bytes = empty_bf.into_bytes();
    let request = tonic::Request::new(ChunkNegotiateRequest {
        want: vec![HASH_BLOOM.to_owned()],
        have_chunks: Vec::new(),
        have: Vec::new(),
        have_chunks_bloom: empty_bytes,
        bloom_num_hashes: num_hashes,
    });
    let response = grpc_client
        .negotiate_chunks(request)
        .await
        .unwrap()
        .into_inner();

    assert!(
        !response.missing_chunks.is_empty(),
        "empty bloom filter should report missing chunks"
    );
    assert!(response.total_chunk_size > 0);
}

#[tokio::test]
async fn test_castore_push_negotiate_rpc() {
    let server = TestServer::start_castore_with_tokens(&["writer"]);
    let client = reqwest::Client::new();
    let base = server.base_url();

    // Push a path first so the server has CAS data.
    let content = b"push negotiate test data";
    let nar_data = build_test_nar(content);
    push_nar_to_castore(
        &client,
        &base,
        HASH_PNEG1,
        "pushpkg",
        "1.0",
        &nar_data,
        "test_token_writer",
    )
    .await;

    use ekapkgs_protocol::ekapkgs::v1::cache_service_client::CacheServiceClient;
    use ekapkgs_protocol::ekapkgs::v1::{B3Digest, CaDirectoryData, CaNode, PushNegotiateRequest};

    let mut grpc_client = CacheServiceClient::connect(base.clone())
        .await
        .unwrap()
        .max_decoding_message_size(64 * 1024 * 1024);

    // PushNegotiate for a path that already exists — should return already_exists=true.
    let request = tonic::Request::new(PushNegotiateRequest {
        store_path_hash: HASH_PNEG1.to_owned(),
        root_node: Some(CaNode { node: None }),
        directories: Vec::new(),
        file_chunk_mappings: Vec::new(),
    });
    let response = grpc_client
        .push_negotiate(request)
        .await
        .unwrap()
        .into_inner();

    assert!(
        response.already_exists,
        "push negotiate for existing path should return already_exists=true"
    );
    assert!(response.missing_chunks.is_empty());

    // PushNegotiate for a path that doesn't exist — should return missing chunks.
    // Decompose a NAR to get real CAS metadata.
    use ekapkgs_nix::decompose::decompose_nar;
    use ekapkgs_nix::nar::parse_nar;

    let new_content = b"new package data for push negotiate";
    let new_nar = build_test_nar(new_content);
    let nar_node = parse_nar(&new_nar).unwrap();
    let result = decompose_nar(&nar_node);

    let directories: Vec<CaDirectoryData> = result
        .directories
        .iter()
        .map(|(digest, dir)| CaDirectoryData {
            digest: Some(B3Digest {
                digest: digest.to_vec(),
            }),
            directory: Some(dir.clone()),
        })
        .collect();

    let request = tonic::Request::new(PushNegotiateRequest {
        store_path_hash: HASH_PNEG2.to_owned(),
        root_node: Some(result.root_node),
        directories,
        file_chunk_mappings: result.file_chunk_mappings,
    });
    let response = grpc_client
        .push_negotiate(request)
        .await
        .unwrap()
        .into_inner();

    assert!(!response.already_exists);
    assert!(
        !response.missing_chunks.is_empty(),
        "server should report missing chunks for new path"
    );

    // Upload the missing chunks, then the NAR + narinfo.
    for missing in &response.missing_chunks {
        let d: [u8; 32] = missing.digest.as_slice().try_into().unwrap();
        let chunk_data = result
            .chunks
            .iter()
            .find(|c| c.digest == d)
            .expect("missing chunk should be in decompose result");
        let hex: String = d.iter().map(|b| format!("{b:02x}")).collect();
        let resp = client
            .put(format!("{base}/cas/chunk/{hex}"))
            .header("Authorization", "Bearer test_token_writer")
            .body(chunk_data.data.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
    }

    push_nar_to_castore(
        &client,
        &base,
        HASH_PNEG2,
        "newpush",
        "2.0",
        &new_nar,
        "test_token_writer",
    )
    .await;

    // Verify the NAR can be retrieved.
    let resp = client
        .get(format!("{base}/nar/{HASH_PNEG2}.nar"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.bytes().await.unwrap().as_ref(), new_nar.as_slice());
}

#[tokio::test]
async fn test_castore_push_negotiate_on_filesystem_backend() {
    // PushNegotiate on a non-CAS server should return Unimplemented.
    let server = TestServer::start();

    use ekapkgs_protocol::ekapkgs::v1::cache_service_client::CacheServiceClient;
    use ekapkgs_protocol::ekapkgs::v1::{CaNode, PushNegotiateRequest};

    let mut grpc_client = CacheServiceClient::connect(server.base_url())
        .await
        .unwrap()
        .max_decoding_message_size(64 * 1024 * 1024);

    let request = tonic::Request::new(PushNegotiateRequest {
        store_path_hash: HASH_MISS.to_owned(),
        root_node: Some(CaNode { node: None }),
        directories: Vec::new(),
        file_chunk_mappings: Vec::new(),
    });
    let result = grpc_client.push_negotiate(request).await;

    assert!(result.is_err());
    let status = result.unwrap_err();
    assert_eq!(status.code(), tonic::Code::Unimplemented);
}

#[tokio::test]
async fn test_castore_nested_directory_streaming() {
    let server = TestServer::start_castore_with_tokens(&["writer"]);
    let client = reqwest::Client::new();
    let base = server.base_url();

    // Build a NAR with nested directories: top/sub/file.txt, top/link -> sub
    let mut buf = Vec::new();
    nar_write_str(&mut buf, "nix-archive-1");
    nar_write_str(&mut buf, "(");
    nar_write_str(&mut buf, "type");
    nar_write_str(&mut buf, "directory");

    // entry: sub (directory containing file.txt)
    nar_write_str(&mut buf, "entry");
    nar_write_str(&mut buf, "(");
    nar_write_str(&mut buf, "name");
    nar_write_str(&mut buf, "sub");
    nar_write_str(&mut buf, "node");
    nar_write_str(&mut buf, "(");
    nar_write_str(&mut buf, "type");
    nar_write_str(&mut buf, "directory");
    // sub/file.txt
    nar_write_str(&mut buf, "entry");
    nar_write_str(&mut buf, "(");
    nar_write_str(&mut buf, "name");
    nar_write_str(&mut buf, "file.txt");
    nar_write_str(&mut buf, "node");
    nar_write_str(&mut buf, "(");
    nar_write_str(&mut buf, "type");
    nar_write_str(&mut buf, "regular");
    nar_write_str(&mut buf, "contents");
    nar_write_bytes(&mut buf, b"nested file content for streaming test");
    nar_write_str(&mut buf, ")");
    nar_write_str(&mut buf, ")");
    nar_write_str(&mut buf, ")"); // close sub dir
    nar_write_str(&mut buf, ")"); // close sub entry

    // entry: symlink -> sub
    nar_write_str(&mut buf, "entry");
    nar_write_str(&mut buf, "(");
    nar_write_str(&mut buf, "name");
    nar_write_str(&mut buf, "symlink");
    nar_write_str(&mut buf, "node");
    nar_write_str(&mut buf, "(");
    nar_write_str(&mut buf, "type");
    nar_write_str(&mut buf, "symlink");
    nar_write_str(&mut buf, "target");
    nar_write_str(&mut buf, "sub");
    nar_write_str(&mut buf, ")");
    nar_write_str(&mut buf, ")");

    nar_write_str(&mut buf, ")"); // close top dir

    let nar_data = buf;
    push_nar_to_castore(
        &client,
        &base,
        HASH_NEST,
        "nestedpkg",
        "1.0",
        &nar_data,
        "test_token_writer",
    )
    .await;

    // Verify NAR roundtrip via HTTP GET (uses streaming CAS reassembly).
    let resp = client
        .get(format!("{base}/nar/{HASH_NEST}.nar"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.bytes().await.unwrap().as_ref(), nar_data.as_slice());

    // Also verify via gRPC streaming.
    use ekapkgs_protocol::ekapkgs::v1::StreamNarsRequest;
    use ekapkgs_protocol::ekapkgs::v1::cache_service_client::CacheServiceClient;

    let mut grpc_client = CacheServiceClient::connect(base.clone()).await.unwrap();
    let request = tonic::Request::new(StreamNarsRequest {
        path_hashes: vec![HASH_NEST.to_owned()],
    });
    let mut stream = grpc_client.stream_nars(request).await.unwrap().into_inner();

    let mut received = Vec::new();
    while let Some(chunk) = stream.message().await.unwrap() {
        received.extend_from_slice(&chunk.data);
    }
    assert_eq!(received, nar_data);

    // Verify chunk negotiate returns directories and file mappings.
    use ekapkgs_protocol::ekapkgs::v1::ChunkNegotiateRequest;

    let mut grpc_client = CacheServiceClient::connect(base.clone())
        .await
        .unwrap()
        .max_decoding_message_size(64 * 1024 * 1024);
    let request = tonic::Request::new(ChunkNegotiateRequest {
        want: vec![HASH_NEST.to_owned()],
        have_chunks: Vec::new(),
        have: Vec::new(),
        have_chunks_bloom: Vec::new(),
        bloom_num_hashes: 0,
    });
    let response = grpc_client
        .negotiate_chunks(request)
        .await
        .unwrap()
        .into_inner();

    assert_eq!(response.path_mappings.len(), 1);
    assert!(
        !response.directories.is_empty(),
        "nested directory NAR should produce directory metadata"
    );
    assert!(!response.file_chunk_mappings.is_empty());
    assert!(!response.missing_chunks.is_empty());
}

#[tokio::test]
async fn test_cache_status_filesystem() {
    let server = TestServer::start();
    let base = server.base_url();

    use ekapkgs_protocol::ekapkgs::v1::CacheStatusRequest;
    use ekapkgs_protocol::ekapkgs::v1::cache_service_client::CacheServiceClient;

    let mut grpc_client = CacheServiceClient::connect(base.clone())
        .await
        .unwrap()
        .max_decoding_message_size(64 * 1024 * 1024);
    let response = grpc_client
        .cache_status(tonic::Request::new(CacheStatusRequest {}))
        .await
        .unwrap()
        .into_inner();

    assert_eq!(response.backend, "filesystem");
    // Filesystem backend doesn't populate CAS fields.
    assert_eq!(response.chunks, 0);
    assert_eq!(response.chunk_bytes, 0);
}

#[tokio::test]
async fn test_cache_status_castore() {
    let server = TestServer::start_castore_with_tokens(&["writer"]);
    let client = reqwest::Client::new();
    let base = server.base_url();

    // Push two NARs with shared content to exercise dedup.
    let shared = b"shared content for status test!!";
    let nar1 = build_test_nar(shared);
    let nar2 = build_test_nar(shared);
    push_nar_to_castore(
        &client,
        &base,
        HASH_DUP1,
        "statpkg1",
        "1.0",
        &nar1,
        "test_token_writer",
    )
    .await;
    push_nar_to_castore(
        &client,
        &base,
        HASH_DUP2,
        "statpkg2",
        "1.0",
        &nar2,
        "test_token_writer",
    )
    .await;

    use ekapkgs_protocol::ekapkgs::v1::CacheStatusRequest;
    use ekapkgs_protocol::ekapkgs::v1::cache_service_client::CacheServiceClient;

    let mut grpc_client = CacheServiceClient::connect(base.clone())
        .await
        .unwrap()
        .max_decoding_message_size(64 * 1024 * 1024);
    let response = grpc_client
        .cache_status(tonic::Request::new(CacheStatusRequest {}))
        .await
        .unwrap()
        .into_inner();

    assert_eq!(response.backend, "castore");
    assert_eq!(response.store_paths, 2);
    assert!(response.total_nar_size > 0);
    assert!(response.chunks > 0);
    assert!(response.chunk_bytes > 0);
    assert!(response.unique_files > 0);
    assert!(response.total_file_chunk_refs > 0);
    // Shared content means logical size >= physical size.
    assert!(response.total_nar_size >= response.chunk_bytes);
}

#[tokio::test]
async fn test_cache_status_gc_disabled() {
    let server = TestServer::start_castore();
    use ekapkgs_protocol::ekapkgs::v1::CacheStatusRequest;
    use ekapkgs_protocol::ekapkgs::v1::cache_service_client::CacheServiceClient;

    let mut grpc_client = CacheServiceClient::connect(server.base_url())
        .await
        .unwrap();
    let response = grpc_client
        .cache_status(tonic::Request::new(CacheStatusRequest {}))
        .await
        .unwrap()
        .into_inner();
    let gc = response.gc.expect("gc status is always set");
    assert!(!gc.enabled);
    assert_eq!(gc.max_size, 0);
}

#[tokio::test]
async fn test_cache_status_gc_castore() {
    // A 1 KiB limit: any push puts the store over it. The first check runs
    // at startup on an empty store; the next one, 3s later, finds the pushes
    // finished, so eviction can't race them.
    let server = TestServer::start_castore_with_config(
        &["writer"],
        "",
        "\n[storage.gc]\nmax_size = \"1KiB\"\ntarget_size = \"0\"\ngc_interval_secs = 3\n",
    );
    let client = reqwest::Client::new();
    let base = server.base_url();

    // Distinct content so the second push adds chunks the first didn't.
    let nar1 = build_test_nar(&[b'a'; 4096]);
    let nar2 = build_test_nar(&[b'b'; 4096]);
    push_nar_to_castore(
        &client,
        &base,
        HASH_DUP1,
        "gcpkg1",
        "1.0",
        &nar1,
        "test_token_writer",
    )
    .await;
    push_nar_to_castore(
        &client,
        &base,
        HASH_DUP2,
        "gcpkg2",
        "1.0",
        &nar2,
        "test_token_writer",
    )
    .await;

    use ekapkgs_protocol::ekapkgs::v1::CacheStatusRequest;
    use ekapkgs_protocol::ekapkgs::v1::cache_service_client::CacheServiceClient;

    let mut grpc_client = CacheServiceClient::connect(base.clone()).await.unwrap();
    let mut response = None;
    for _ in 0..150 {
        let r = grpc_client
            .cache_status(tonic::Request::new(CacheStatusRequest {}))
            .await
            .unwrap()
            .into_inner();
        if r.gc.as_ref().is_some_and(|g| g.last_run_unix > 0) {
            response = Some(r);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let response = response.expect("GC did not run within 15 seconds");
    let gc = response.gc.unwrap();

    assert!(gc.enabled);
    assert_eq!(gc.max_size, 1024);
    assert_eq!(gc.target_size, 0);
    assert_eq!(gc.interval_secs, 3);
    assert!(!gc.size_measure.is_empty());
    assert!(gc.last_check_unix > 0);
    assert!(gc.last_run_paths_evicted > 0);
    assert!(gc.last_run_bytes_freed > 0);
    assert!(gc.last_run_size_before > gc.max_size);
    assert!(gc.last_error.is_empty(), "{}", gc.last_error);
    // The startup history snapshot is the baseline for the windows.
    assert_eq!(gc.bytes_freed_24h, response.gc_bytes_freed);
    assert_eq!(gc.bytes_freed_7d, response.gc_bytes_freed);
    assert_eq!(gc.paths_evicted_7d, response.gc_paths_evicted);
    assert!(gc.bytes_freed_7d_covered_secs <= 7 * 86_400);
}

#[tokio::test]
async fn test_ekapkgs_cache_info_filesystem() {
    let server = TestServer::start();
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{}/ekapkgs-cache-info", server.base_url()))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(body.contains("Backend: filesystem"));
    assert!(body.contains("GCRuns:"));
}

#[tokio::test]
async fn test_ekapkgs_cache_info_castore() {
    let server = TestServer::start_castore_with_tokens(&["writer"]);
    let client = reqwest::Client::new();
    let base = server.base_url();

    // Push a NAR so stats are non-zero.
    let nar_data = build_test_nar(b"cache info http test content");
    push_nar_to_castore(
        &client,
        &base,
        HASH_NEG,
        "infopkg",
        "1.0",
        &nar_data,
        "test_token_writer",
    )
    .await;

    let resp = client
        .get(format!("{base}/ekapkgs-cache-info"))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(body.contains("Backend: castore"));
    assert!(body.contains("StorePaths: 1"));
    assert!(body.contains("Chunks:"));
    assert!(body.contains("ChunkBytes:"));
    assert!(body.contains("UniqueFiles:"));
    assert!(body.contains("FileChunkRefs:"));
    assert!(body.contains("TotalNarSize:"));
}

// ===== Queued uploads =====

/// Concurrent NAR ingests the server allows (`ekapkgs_serve::PUSH_PERMITS`).
const PUSH_PERMITS: usize = 4;

/// Hashes for uploads that hold an ingest slot without finishing.
const HASH_STALLED: [&str; PUSH_PERMITS] = [
    "s0s0s0s0s0s0s0s0s0s0s0s0s0s0s0s0",
    "s1s1s1s1s1s1s1s1s1s1s1s1s1s1s1s1",
    "s2s2s2s2s2s2s2s2s2s2s2s2s2s2s2s2",
    "s3s3s3s3s3s3s3s3s3s3s3s3s3s3s3s3",
];
const HASH_QUEUED: &str = "q0q0q0q0q0q0q0q0q0q0q0q0q0q0q0q0";

/// Start a NAR upload and stop sending partway: the server gives it an
/// ingest slot, which stays taken until the returned connection is dropped.
async fn start_stalled_upload(port: u16, hash: &str, token: &str) -> tokio::net::TcpStream {
    use tokio::io::AsyncWriteExt;

    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let head = format!(
        "PUT /nar/{hash}.nar HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer \
         {token}\r\nContent-Length: 1000000\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    // The start of a NAR, so the ingest begins and waits for the rest.
    let mut nar = Vec::new();
    nar_write_str(&mut nar, "nix-archive-1");
    stream.write_all(&nar).await.unwrap();
    stream
}

/// Occupy every ingest slot, then push a 64 MiB NAR (far more than the
/// socket buffers hold) with a client whose TCP user timeout is 2s, and free
/// the slots only after that timeout has passed. This is what reqwest-based
/// clients (30s by default) ran into behind long ingests.
async fn push_behind_stalled_uploads(server: &TestServer, nar: &[u8]) -> reqwest::Result<u16> {
    let token = "test_token_writer";
    let mut stalled = Vec::new();
    for hash in HASH_STALLED {
        stalled.push(start_stalled_upload(server.port, hash, token).await);
    }
    // Let the server hand the stalled uploads their slots first.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    let client = reqwest::Client::builder()
        .tcp_user_timeout(std::time::Duration::from_secs(2))
        .build()
        .unwrap();
    let upload = client
        .put(format!("{}/nar/{HASH_QUEUED}.nar", server.base_url()))
        .header("Authorization", format!("Bearer {token}"))
        .body(nar.to_vec())
        .send();
    let release = async {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        drop(stalled);
    };
    let (result, ()) = tokio::join!(upload, release);
    result.map(|resp| resp.status().as_u16())
}

fn queued_test_nar() -> Vec<u8> {
    build_dir_test_nar(&[("big", &vec![7u8; 64 << 20])])
}

#[tokio::test]
async fn test_queued_upload_is_spooled_not_stalled() {
    let server = TestServer::start_castore_with_tokens(&["writer"]);
    let nar = queued_test_nar();

    let status = push_behind_stalled_uploads(&server, &nar)
        .await
        .expect("queued upload should keep moving while it waits for a slot");
    assert_eq!(status, 200);

    // The spooled body was ingested intact.
    let resp = reqwest::get(format!("{}/nar/{HASH_QUEUED}.nar", server.base_url()))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert!(resp.bytes().await.unwrap() == nar, "NAR read back differs");
}

#[tokio::test]
async fn test_unspooled_queued_upload_abort_is_logged() {
    let mut server =
        TestServer::start_castore_with_server_config(&["writer"], "upload_spool_max_size = \"0\"");
    let nar = queued_test_nar();

    // Without spooling the server leaves the body unread, and the client's
    // kernel drops the connection after its TCP user timeout.
    let err = push_behind_stalled_uploads(&server, &nar)
        .await
        .expect_err("upload left unread past the client's TCP user timeout");
    assert!(err.is_request(), "unexpected error: {err:?}");

    // Give the server a moment to notice once it picks the upload up.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let log = server.stop_and_read_log();
    assert!(
        log.contains(&format!("NAR upload {HASH_QUEUED}.nar from 127.0.0.1:"))
            && log.contains("cut off"),
        "server log should say which upload was cut off:\n{log}"
    );
    assert!(
        log.contains("with the body unread"),
        "server log should say the body was left unread:\n{log}"
    );
}
