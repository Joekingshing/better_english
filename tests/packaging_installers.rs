use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tempfile::TempDir;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_herdr-coach"))
}

fn sample_main_layout() -> &'static str {
    r#"{
  "id": "root",
  "type": "row",
  "children": [
    {
      "id": "main",
      "type": "block",
      "background": "border",
      "content": { "tab": "active" }
    }
  ]
}"#
}

async fn spawn_http_stub(
    handler: impl Fn(String) -> (u16, &'static str, Vec<u8>) + Send + Sync + 'static,
) -> (String, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind loopback release server");
    let addr = listener.local_addr().unwrap();
    let handler = std::sync::Arc::new(handler);
    let handle = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let h = std::sync::Arc::clone(&handler);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let (status, content_type, body) = h(req);
                let reason = match status {
                    200 => "OK",
                    404 => "Not Found",
                    _ => "Error",
                };
                let header = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(header.as_bytes()).await;
                let _ = sock.write_all(&body).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    (format!("http://127.0.0.1:{}", addr.port()), handle)
}

#[cfg(unix)]
fn host_unix_target() -> &'static str {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "aarch64-apple-darwin"
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        "x86_64-unknown-linux-gnu"
    } else {
        "aarch64-apple-darwin"
    }
}

#[cfg(unix)]
fn write_fake_herdr_app(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join("herdr-app");
    std::fs::write(
        &p,
        "#!/bin/sh\ncase \"$1\" in\n  --version) echo \"herdr-app 0.1.21\"; exit 0 ;;\n  check) exit 0 ;;\n  *) exit 1 ;;\nesac\n",
    )
    .unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

#[cfg(unix)]
fn create_tar_gz_with_binary(bin: &Path, staging_dir: &Path, archive_name: &str) -> Vec<u8> {
    use std::os::unix::fs::PermissionsExt;
    let payload_dir = staging_dir.join("payload");
    std::fs::create_dir_all(&payload_dir).unwrap();
    let packaged_bin = payload_dir.join("herdr-coach");
    std::fs::copy(bin, &packaged_bin).unwrap();
    std::fs::set_permissions(&packaged_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let archive_path = staging_dir.join(archive_name);
    let status = Command::new("tar")
        .args(["-czf"])
        .arg(&archive_path)
        .arg("-C")
        .arg(&payload_dir)
        .arg("herdr-coach")
        .status()
        .expect("invoke tar to create release archive");
    assert!(status.success(), "tar -czf failed");
    std::fs::read(&archive_path).unwrap()
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn install_sh_downloads_verifies_sha256_installs_binary_and_runs_install_no_keys() {
    use herdr_coach::herdr::layout::sha256_hex;
    use std::os::unix::fs::PermissionsExt;

    let install_sh = repo_root().join("scripts/install.sh");
    assert!(
        install_sh.is_file(),
        "expected POSIX installer at {}",
        install_sh.display()
    );

    let sandbox = TempDir::new().unwrap();
    let app_home = sandbox.path().join("herdr-app");
    let coach_home = sandbox.path().join("herdr-coach");
    let install_dir = sandbox.path().join("local-bin");
    let fake_bin_dir = sandbox.path().join("fake-bin");
    std::fs::create_dir_all(app_home.join("layouts")).unwrap();
    std::fs::create_dir_all(&coach_home).unwrap();
    std::fs::create_dir_all(&fake_bin_dir).unwrap();
    std::fs::write(app_home.join("layouts/main.json"), sample_main_layout()).unwrap();
    let initial_keys = "{\"global\":{\"cmd-t\":\"tab.new\"}}\n";
    std::fs::write(app_home.join("keys.json"), initial_keys).unwrap();
    let fake_herdr = write_fake_herdr_app(&fake_bin_dir);

    let target = host_unix_target();
    let asset_name = format!("herdr-coach-v0.1.0-{target}.tar.gz");
    let archive_bytes = create_tar_gz_with_binary(&bin_path(), sandbox.path(), &asset_name);
    let good_sha = sha256_hex(&archive_bytes);

    let asset_name_cb = asset_name.clone();
    let archive_cb = archive_bytes.clone();
    let sha_cb = good_sha.clone();
    let (base_url, server) = spawn_http_stub(move |req| {
        let path = req
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .unwrap_or("/");
        if path == "/releases/latest" {
            let host = req
                .lines()
                .find(|l| l.to_ascii_lowercase().starts_with("host:"))
                .and_then(|l| l.split_once(':'))
                .map(|(_, v)| v.trim().to_string())
                .unwrap_or_else(|| "127.0.0.1".to_string());
            let body = serde_json::json!({
                "tag_name": "v0.1.0",
                "assets": [
                    {
                        "name": asset_name_cb,
                        "browser_download_url": format!("http://{host}/download/{asset_name_cb}")
                    },
                    {
                        "name": "SHA256SUMS",
                        "browser_download_url": format!("http://{host}/download/SHA256SUMS")
                    }
                ]
            })
            .to_string()
            .into_bytes();
            (200, "application/json", body)
        } else if path == "/download/SHA256SUMS" {
            (
                200,
                "text/plain",
                format!("{sha_cb}  {asset_name_cb}\n").into_bytes(),
            )
        } else if path == format!("/download/{asset_name_cb}") {
            (200, "application/gzip", archive_cb.clone())
        } else {
            (404, "text/plain", b"not found".to_vec())
        }
    })
    .await;

    let out = Command::new("/bin/sh")
        .arg(&install_sh)
        .arg("--no-keys")
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .env("HERDR_COACH_INSTALL_DIR", &install_dir)
        .env(
            "HERDR_COACH_RELEASES_API_URL",
            format!("{base_url}/releases/latest"),
        )
        .env("HERDR_COACH_TARGET", target)
        .stdin(Stdio::null())
        .output()
        .expect("run scripts/install.sh");

    server.abort();

    assert!(
        out.status.success(),
        "install.sh failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let installed_bin = install_dir.join("herdr-coach");
    assert!(installed_bin.is_file(), "expected installed binary");
    let mode = std::fs::metadata(&installed_bin).unwrap().permissions().mode();
    assert_ne!(mode & 0o111, 0, "installed binary must be executable");

    // Verify `herdr-coach install --no-keys` ran end-to-end
    assert!(app_home.join("mods/coach-composer/main.js").is_file());
    assert!(app_home.join("mods/coach-lookup/main.js").is_file());
    assert!(app_home.join("layouts/main-coach.json").is_file());
    assert_eq!(
        std::fs::read_to_string(app_home.join("keys.json")).unwrap(),
        initial_keys,
        "--no-keys passthrough must leave keys.json untouched"
    );

    let install_js =
        std::fs::read_to_string(app_home.join("mods/coach-composer/install.js")).unwrap();
    let canon_installed =
        std::fs::canonicalize(&installed_bin).unwrap_or_else(|_| installed_bin.clone());
    assert!(
        install_js.contains(&canon_installed.display().to_string()),
        "install.js should point HOST_BIN at newly installed binary ({}), got:\n{install_js}",
        canon_installed.display()
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn install_sh_rejects_corrupted_or_missing_sha256_without_installing() {
    let install_sh = repo_root().join("scripts/install.sh");
    let sandbox = TempDir::new().unwrap();
    let app_home = sandbox.path().join("herdr-app");
    let coach_home = sandbox.path().join("herdr-coach");
    let install_dir = sandbox.path().join("local-bin");
    std::fs::create_dir_all(app_home.join("layouts")).unwrap();
    std::fs::write(app_home.join("layouts/main.json"), sample_main_layout()).unwrap();

    let target = host_unix_target();
    let asset_name = format!("herdr-coach-v0.1.0-{target}.tar.gz");
    let archive_bytes = create_tar_gz_with_binary(&bin_path(), sandbox.path(), &asset_name);

    let bad_sha_mode = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let bad_mode_cb = std::sync::Arc::clone(&bad_sha_mode);
    let asset_name_cb = asset_name.clone();
    let archive_cb = archive_bytes.clone();

    let (base_url, server) = spawn_http_stub(move |req| {
        let path = req
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .unwrap_or("/");
        if path == "/releases/latest" {
            let host = req
                .lines()
                .find(|l| l.to_ascii_lowercase().starts_with("host:"))
                .and_then(|l| l.split_once(':'))
                .map(|(_, v)| v.trim().to_string())
                .unwrap_or_else(|| "127.0.0.1".to_string());
            let body = serde_json::json!({
                "tag_name": "v0.1.0",
                "assets": [
                    {
                        "name": asset_name_cb,
                        "browser_download_url": format!("http://{host}/download/{asset_name_cb}")
                    },
                    {
                        "name": "SHA256SUMS",
                        "browser_download_url": format!("http://{host}/download/SHA256SUMS")
                    }
                ]
            })
            .to_string()
            .into_bytes();
            (200, "application/json", body)
        } else if path == "/download/SHA256SUMS" {
            let body = if bad_mode_cb.load(std::sync::atomic::Ordering::SeqCst) {
                format!("{}  {asset_name_cb}\n", "0".repeat(64))
            } else {
                format!("{}  other-asset.tar.gz\n", "a".repeat(64))
            };
            (200, "text/plain", body.into_bytes())
        } else if path == format!("/download/{asset_name_cb}") {
            (200, "application/gzip", archive_cb.clone())
        } else {
            (404, "text/plain", b"not found".to_vec())
        }
    })
    .await;

    // 1. Mismatched SHA256 must fail loudly and never install binary or mods
    let out_mismatch = Command::new("/bin/sh")
        .arg(&install_sh)
        .arg("--no-keys")
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_COACH_INSTALL_DIR", &install_dir)
        .env(
            "HERDR_COACH_RELEASES_API_URL",
            format!("{base_url}/releases/latest"),
        )
        .env("HERDR_COACH_TARGET", target)
        .stdin(Stdio::null())
        .output()
        .expect("run scripts/install.sh with bad checksum");

    assert!(
        !out_mismatch.status.success(),
        "install.sh MUST reject corrupted SHA256SUMS"
    );
    let stderr_mismatch = String::from_utf8_lossy(&out_mismatch.stderr).to_lowercase();
    assert!(
        stderr_mismatch.contains("sha256") || stderr_mismatch.contains("checksum"),
        "expected SHA256 mismatch error message, got: {stderr_mismatch}"
    );
    assert!(
        !install_dir.join("herdr-coach").exists(),
        "corrupted artifact must never be installed"
    );
    assert!(!app_home.join("mods/coach-composer").exists());

    // 2. Missing asset entry in SHA256SUMS must also fail loudly
    bad_sha_mode.store(false, std::sync::atomic::Ordering::SeqCst);
    let out_missing = Command::new("/bin/sh")
        .arg(&install_sh)
        .arg("--no-keys")
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_COACH_INSTALL_DIR", &install_dir)
        .env(
            "HERDR_COACH_RELEASES_API_URL",
            format!("{base_url}/releases/latest"),
        )
        .env("HERDR_COACH_TARGET", target)
        .stdin(Stdio::null())
        .output()
        .expect("run scripts/install.sh with missing SHA256 entry");

    server.abort();

    assert!(
        !out_missing.status.success(),
        "install.sh MUST reject SHA256SUMS missing the asset entry"
    );
    assert!(!install_dir.join("herdr-coach").exists());
}

#[cfg(unix)]
#[test]
fn install_sh_rejects_macos_x86_64_explicitly() {
    let install_sh = repo_root().join("scripts/install.sh");
    let out = Command::new("/bin/sh")
        .arg(&install_sh)
        .env("HERDR_COACH_TEST_OS", "Darwin")
        .env("HERDR_COACH_TEST_ARCH", "x86_64")
        .stdin(Stdio::null())
        .output()
        .expect("run scripts/install.sh with Darwin/x86_64");

    assert!(!out.status.success(), "macOS x86_64 must be rejected in v1");
    let stderr = String::from_utf8_lossy(&out.stderr).to_lowercase();
    assert!(
        stderr.contains("arm64") || stderr.contains("apple silicon"),
        "error should explain macOS arm64 requirement, got: {stderr}"
    );
}

#[test]
fn install_ps1_contract_covers_target_checksum_path_and_install_handoff() {
    let ps1_path = repo_root().join("scripts/install.ps1");
    assert!(
        ps1_path.is_file(),
        "expected PowerShell installer at {}",
        ps1_path.display()
    );
    let content = std::fs::read_to_string(&ps1_path).expect("read scripts/install.ps1");

    // Must target Windows x86_64 release artifact and verify SHA256SUMS
    assert!(content.contains("x86_64-pc-windows-msvc"));
    assert!(content.contains("SHA256SUMS"));
    assert!(
        content.contains("SHA256") && content.contains("ComputeHash"),
        "install.ps1 must verify SHA256 via .NET Cryptography"
    );

    // Must install under %LOCALAPPDATA%\Programs\herdr-coach\herdr-coach.exe
    assert!(content.contains("LOCALAPPDATA"));
    assert!(content.contains("Programs"));
    assert!(content.contains("herdr-coach.exe"));

    // Must update User PATH idempotently via Environment API
    assert!(content.contains("GetEnvironmentVariable(\"Path\", \"User\")"));
    assert!(content.contains("SetEnvironmentVariable(\"Path\""));

    // Must support loopback / automated overrides and run `herdr-coach.exe install`
    assert!(content.contains("HERDR_COACH_RELEASES_API_URL"));
    assert!(content.contains("HERDR_COACH_NO_KEYS"));
    assert!(content.contains("--no-keys"));
    assert!(
        content.contains("install @installArgs") || content.contains("\"install\""),
        "install.ps1 must invoke `herdr-coach.exe install`"
    );

    // Ensure balanced braces / no obvious syntax corruption
    let open_braces = content.chars().filter(|&c| c == '{').count();
    let close_braces = content.chars().filter(|&c| c == '}').count();
    assert_eq!(
        open_braces, close_braces,
        "scripts/install.ps1 has unbalanced braces ({open_braces} vs {close_braces})"
    );
}

#[test]
fn homebrew_formula_template_targets_macos_arm64_and_renders_valid_ruby() {
    let tmpl_path = repo_root().join("packaging/homebrew/herdr-coach.rb.tmpl");
    assert!(
        tmpl_path.is_file(),
        "expected Homebrew formula template at {}",
        tmpl_path.display()
    );
    let tmpl = std::fs::read_to_string(&tmpl_path).expect("read Homebrew formula template");

    assert!(tmpl.contains("class HerdrCoach < Formula"));
    assert!(tmpl.contains("https://github.com/Joekingshing/better_english"));
    assert!(tmpl.contains("aarch64-apple-darwin.tar.gz"));
    assert!(tmpl.contains("depends_on :macos"));
    assert!(tmpl.contains("depends_on arch: :arm64"));
    assert!(tmpl.contains("{{VERSION}}"));
    assert!(tmpl.contains("{{SHA256_DARWIN_ARM64}}"));
    assert!(tmpl.contains("herdr-coach install"));
    assert!(tmpl.contains("herdr-coach sync"));

    let rendered = tmpl
        .replace("{{VERSION}}", "0.1.0")
        .replace("{{SHA256_DARWIN_ARM64}}", &"a".repeat(64));
    assert!(
        !rendered.contains("{{"),
        "rendered Homebrew formula still contains unresolved placeholders:\n{rendered}"
    );

    // If ruby is installed on this host/runner, verify valid Ruby syntax directly.
    if let Ok(status) = Command::new("ruby").arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status() {
        if status.success() {
            let tmp = TempDir::new().unwrap();
            let rb = tmp.path().join("herdr-coach.rb");
            std::fs::write(&rb, &rendered).unwrap();
            let check = Command::new("ruby")
                .args(["-c"])
                .arg(&rb)
                .output()
                .expect("run ruby -c on rendered Homebrew formula");
            assert!(
                check.status.success(),
                "rendered Homebrew formula failed `ruby -c`:\n{}",
                String::from_utf8_lossy(&check.stderr)
            );
        }
    }
}

#[test]
fn recipe_and_readme_document_no_keys_consent_and_distribution_channels() {
    let recipe_path = repo_root().join("RECIPE.md");
    assert!(recipe_path.is_file(), "expected RECIPE.md at repo root");
    let recipe = std::fs::read_to_string(&recipe_path).unwrap();

    assert!(recipe.contains("--no-keys"), "RECIPE.md must default to --no-keys");
    assert!(
        recipe.contains("keys.json"),
        "RECIPE.md must explain keys.json behavior"
    );
    assert!(
        recipe.to_lowercase().contains("consent"),
        "RECIPE.md must require explicit user consent before editing keys.json"
    );
    assert!(recipe.contains("joekingshing/tap/herdr-coach"));
    assert!(recipe.contains("scripts/install.sh"));
    assert!(recipe.contains("scripts/install.ps1"));
    assert!(recipe.contains("herdr-coach doctor"));
    assert!(recipe.contains("herdr-coach uninstall"));
    assert!(recipe.contains("Prompt Coaching"));
    assert!(recipe.contains("Selection Lookup"));
    assert!(recipe.contains("Coach Backend"));

    let readme_path = repo_root().join("README.md");
    assert!(readme_path.is_file(), "expected README.md at repo root");
    let readme = std::fs::read_to_string(&readme_path).unwrap();
    assert!(readme.contains("preview.png"));
    assert!(readme.contains("RECIPE.md"));
    assert!(readme.contains("joekingshing/tap/herdr-coach"));
}

#[test]
fn preview_png_is_valid_showcase_screenshot() {
    let preview_path = repo_root().join("preview.png");
    assert!(preview_path.is_file(), "expected preview.png at repo root");
    let bytes = std::fs::read(&preview_path).expect("read preview.png");
    assert!(bytes.len() > 24, "preview.png is unexpectedly small");
    assert_eq!(
        &bytes[..8],
        b"\x89PNG\r\n\x1a\n",
        "preview.png does not have a valid PNG signature"
    );
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    assert!(
        width >= 800 && height >= 500,
        "preview.png dimensions ({width}x{height}) are too small for herdr.dev/mods showcase"
    );
}

#[test]
fn github_actions_workflows_satisfy_ci_release_and_herdr_drift_contracts() {
    let workflows_dir = repo_root().join(".github/workflows");
    let ci_path = workflows_dir.join("ci.yml");
    let release_path = workflows_dir.join("release.yml");
    let drift_path = workflows_dir.join("herdr-drift.yml");

    for p in [&ci_path, &release_path, &drift_path] {
        assert!(p.is_file(), "expected workflow file at {}", p.display());
    }

    let ci = std::fs::read_to_string(&ci_path).unwrap();
    let release = std::fs::read_to_string(&release_path).unwrap();
    let drift = std::fs::read_to_string(&drift_path).unwrap();

    // 1. CI matrix + strict embedded-mod build order
    for runner in ["macos-14", "windows-latest", "ubuntu-latest"] {
        assert!(ci.contains(runner), "ci.yml must include runner {runner}");
    }
    let idx_mod_build = ci
        .find("npm --prefix mods run build")
        .expect("ci.yml must build mods");
    let idx_typecheck = ci
        .find("npm --prefix mods run typecheck")
        .expect("ci.yml must typecheck mods");
    let idx_cargo_test = ci
        .find("cargo test")
        .expect("ci.yml must run cargo test");
    assert!(
        idx_mod_build < idx_typecheck && idx_typecheck < idx_cargo_test,
        "ci.yml must enforce strict embedded-mod build order (mods build -> typecheck -> cargo test)"
    );
    assert!(ci.contains("npm --prefix mods test"));
    assert!(ci.contains("cargo clippy"));
    assert!(ci.contains("herdr-app check"));
    assert!(ci.contains("herdr-coach doctor"));
    assert!(ci.contains("main-coach.bak-"));
    assert!(ci.contains("runner.os == 'Linux'"));

    // 2. Release tag workflow + 3 targets + SHA256SUMS + attestations + Homebrew tap
    assert!(release.contains("v*.*.*"));
    for target in [
        "aarch64-apple-darwin",
        "x86_64-pc-windows-msvc",
        "x86_64-unknown-linux-gnu",
    ] {
        assert!(
            release.contains(target),
            "release.yml must build target {target}"
        );
    }
    assert!(release.contains("SHA256SUMS"));
    assert!(release.contains("actions/attest-build-provenance"));
    assert!(release.contains("attestations: write"));
    assert!(release.contains("id-token: write"));
    assert!(release.contains("Formula/herdr-coach.rb"));
    assert!(release.contains("homebrew-tap"));

    // 3. Daily Herdr drift workflow querying git tags (NOT GitHub Releases)
    assert!(drift.contains("schedule:"));
    assert!(drift.contains("cron:"));
    assert!(drift.contains("workflow_dispatch:"));
    assert!(drift.contains("repos/herdrdev/herdr-app/tags"));
    assert!(
        !drift.contains("repos/herdrdev/herdr-app/releases"),
        "herdr-drift.yml must query git tags, NOT GitHub Releases"
    );
    assert!(drift.contains("api/released/herdr.d.ts"));
    assert!(drift.contains("api/released/gpui-kit.d.ts"));
    assert!(drift.contains("npm --prefix mods run typecheck"));
    assert!(drift.contains("herdr-app check"));
    assert!(drift.contains("gh issue create"));

    // Validate YAML syntax using Ruby stdlib Psych if ruby is available.
    if let Ok(status) = Command::new("ruby").arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status() {
        if status.success() {
            for p in [&ci_path, &release_path, &drift_path] {
                let yaml_check = Command::new("ruby")
                    .args([
                        "-ryaml",
                        "-e",
                        "doc = YAML.safe_load_file(ARGV[0], aliases: true); raise 'empty yaml' unless doc.is_a?(Hash) && doc['jobs'].is_a?(Hash)",
                    ])
                    .arg(p)
                    .output()
                    .expect("validate workflow YAML via Ruby");
                assert!(
                    yaml_check.status.success(),
                    "YAML validation failed for {}:\n{}",
                    p.display(),
                    String::from_utf8_lossy(&yaml_check.stderr)
                );
            }
        }
    }
}

#[cfg(windows)]
fn create_zip_with_binary(bin: &Path, staging_dir: &Path, archive_name: &str) -> Vec<u8> {
    let payload_dir = staging_dir.join("payload");
    std::fs::create_dir_all(&payload_dir).unwrap();
    let packaged_bin = payload_dir.join("herdr-coach.exe");
    std::fs::copy(bin, &packaged_bin).unwrap();

    let archive_path = staging_dir.join(archive_name);
    let ps_cmd = format!(
        "Compress-Archive -Path '{}' -DestinationPath '{}' -Force",
        packaged_bin.display().to_string().replace('\'', "''"),
        archive_path.display().to_string().replace('\'', "''"),
    );
    let status = Command::new("powershell")
        .args(["-NoProfile", "-Command", &ps_cmd])
        .status()
        .expect("invoke PowerShell Compress-Archive");
    assert!(status.success(), "Compress-Archive failed");
    std::fs::read(&archive_path).unwrap()
}

#[cfg(windows)]
fn write_fake_herdr_app_win(dir: &Path) -> PathBuf {
    let p = dir.join("herdr-app.cmd");
    std::fs::write(
        &p,
        "@echo off\r\nif \"%1\"==\"--version\" (\r\n  echo herdr-app 0.1.21\r\n  exit /b 0\r\n)\r\nif \"%1\"==\"check\" (\r\n  exit /b 0\r\n)\r\nexit /b 1\r\n",
    )
    .unwrap();
    p
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn install_ps1_loopback_verifies_sha256_installs_and_rejects_corrupted_archive() {
    use herdr_coach::herdr::layout::sha256_hex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let install_ps1 = repo_root().join("scripts/install.ps1");
    let sandbox = TempDir::new().unwrap();
    let app_home = sandbox.path().join("herdr-app");
    let coach_home = sandbox.path().join("herdr-coach");
    let install_dir = sandbox.path().join("Programs").join("herdr-coach");
    let fake_bin_dir = sandbox.path().join("fake-bin");
    std::fs::create_dir_all(app_home.join("layouts")).unwrap();
    std::fs::create_dir_all(&coach_home).unwrap();
    std::fs::create_dir_all(&fake_bin_dir).unwrap();
    std::fs::write(app_home.join("layouts/main.json"), sample_main_layout()).unwrap();
    let initial_keys = "{\"global\":{\"ctrl-t\":\"tab.new\"}}\n";
    std::fs::write(app_home.join("keys.json"), initial_keys).unwrap();
    let fake_herdr = write_fake_herdr_app_win(&fake_bin_dir);

    let asset_name = "herdr-coach-v0.1.0-x86_64-pc-windows-msvc.zip".to_string();
    let archive_bytes = create_zip_with_binary(&bin_path(), sandbox.path(), &asset_name);
    let good_sha = sha256_hex(&archive_bytes);

    let serve_bad = Arc::new(AtomicBool::new(true));
    let serve_bad_cb = Arc::clone(&serve_bad);
    let asset_name_cb = asset_name.clone();
    let archive_cb = archive_bytes.clone();
    let good_sha_cb = good_sha.clone();

    let (base_url, server) = spawn_http_stub(move |req| {
        let path = req
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .unwrap_or("/");
        if path == "/releases/latest" {
            let host = req
                .lines()
                .find(|l| l.to_ascii_lowercase().starts_with("host:"))
                .and_then(|l| l.split_once(':'))
                .map(|(_, v)| v.trim().to_string())
                .unwrap_or_else(|| "127.0.0.1".to_string());
            let body = serde_json::json!({
                "tag_name": "v0.1.0",
                "assets": [
                    {
                        "name": asset_name_cb,
                        "browser_download_url": format!("http://{host}/download/{asset_name_cb}")
                    },
                    {
                        "name": "SHA256SUMS",
                        "browser_download_url": format!("http://{host}/download/SHA256SUMS")
                    }
                ]
            })
            .to_string()
            .into_bytes();
            (200, "application/json", body)
        } else if path == "/download/SHA256SUMS" {
            let hash = if serve_bad_cb.load(Ordering::SeqCst) {
                "0".repeat(64)
            } else {
                good_sha_cb.clone()
            };
            (
                200,
                "text/plain",
                format!("{hash}  {asset_name_cb}\n").into_bytes(),
            )
        } else if path == format!("/download/{asset_name_cb}") {
            (200, "application/zip", archive_cb.clone())
        } else {
            (404, "text/plain", b"not found".to_vec())
        }
    })
    .await;

    let releases_url = format!("{base_url}/releases/latest");

    // 1. Corrupted checksum must fail before installing binary
    let bad_out = Command::new("powershell")
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            &install_ps1.display().to_string(),
            "-NoKeys",
            "-SkipPathUpdate",
        ])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .env("HERDR_COACH_INSTALL_DIR", &install_dir)
        .env("HERDR_COACH_RELEASES_API_URL", &releases_url)
        .stdin(Stdio::null())
        .output()
        .expect("run scripts/install.ps1 with bad checksum");
    assert!(
        !bad_out.status.success(),
        "install.ps1 MUST reject corrupted SHA256SUMS"
    );
    assert!(
        !install_dir.join("herdr-coach.exe").exists(),
        "corrupted binary must not be installed"
    );

    // 2. Valid checksum installs herdr-coach.exe and runs `install --no-keys`
    serve_bad.store(false, Ordering::SeqCst);
    let ok_out = Command::new("powershell")
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            &install_ps1.display().to_string(),
            "-NoKeys",
            "-SkipPathUpdate",
        ])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .env("HERDR_COACH_INSTALL_DIR", &install_dir)
        .env("HERDR_COACH_RELEASES_API_URL", &releases_url)
        .stdin(Stdio::null())
        .output()
        .expect("run scripts/install.ps1 with valid checksum");

    server.abort();

    assert!(
        ok_out.status.success(),
        "install.ps1 failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&ok_out.stdout),
        String::from_utf8_lossy(&ok_out.stderr)
    );
    assert!(install_dir.join("herdr-coach.exe").is_file());
    assert!(app_home.join("mods/coach-composer/main.js").is_file());
    assert!(app_home.join("mods/coach-lookup/main.js").is_file());
    assert!(app_home.join("layouts/main-coach.json").is_file());
    assert_eq!(
        std::fs::read_to_string(app_home.join("keys.json")).unwrap(),
        initial_keys
    );
    let install_js =
        std::fs::read_to_string(app_home.join("mods/coach-composer/install.js")).unwrap();
    assert!(
        install_js.contains("WSL_BIN") && install_js.contains("/mnt/"),
        "Windows install.js must include /mnt/<drive>/... WSL_BIN, got:\n{install_js}"
    );
}

