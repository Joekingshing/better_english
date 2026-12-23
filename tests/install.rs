use herdr_coach::herdr::install_js::{render_install_js, windows_path_to_wsl};
use herdr_coach::herdr::layout::clone_main_to_main_coach;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_herdr-coach"))
}

fn sample_main_layout() -> &'static str {
    r#"{
  "id": "root",
  "type": "row",
  "children": [
    {
      "id": "sheet",
      "type": "row",
      "children": [
        {
          "id": "main",
          "type": "block",
          "background": "border",
          "content": { "tab": "active" }
        }
      ]
    }
  ]
}"#
}

#[cfg(unix)]
fn write_fake_herdr_app(dir: &Path, name: &str, script_body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join(name);
    std::fs::write(&p, format!("#!/bin/sh\n{script_body}\n")).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

#[test]
fn converts_windows_paths_to_wsl_interop_paths_and_generates_install_js() {
    assert_eq!(
        windows_path_to_wsl(r"C:\Users\dev\AppData\Local\Programs\herdr-coach\herdr-coach.exe"),
        Some("/mnt/c/Users/dev/AppData/Local/Programs/herdr-coach/herdr-coach.exe".to_string())
    );
    assert_eq!(
        windows_path_to_wsl(r"\\?\D:\Tools\herdr-coach.exe"),
        Some("/mnt/d/Tools/herdr-coach.exe".to_string())
    );
    assert_eq!(windows_path_to_wsl("/Users/dev/.local/bin/herdr-coach"), None);

    let win_js = render_install_js(Path::new(r"\\?\C:\Users\dev\herdr-coach.exe"));
    assert!(win_js.contains(r#"export const HOST_BIN = "C:\\Users\\dev\\herdr-coach.exe";"#));
    assert!(win_js.contains(r#"export const WSL_BIN = "/mnt/c/Users/dev/herdr-coach.exe";"#));

    let mac_js = render_install_js(Path::new("/Users/dev/.local/bin/herdr-coach"));
    assert!(mac_js.contains(r#"export const HOST_BIN = "/Users/dev/.local/bin/herdr-coach";"#));
    assert!(mac_js.contains("export const WSL_BIN = null;"));
}

#[test]
fn clones_main_layout_into_main_coach_with_column_wrapper_and_divider() {
    let (cloned, hash) = clone_main_to_main_coach(sample_main_layout()).unwrap();
    assert_eq!(hash.len(), 64);

    let json: serde_json::Value = serde_json::from_str(&cloned).unwrap();
    let wrapped = &json["children"][0]["children"][0];
    assert_eq!(wrapped["id"], "main-coach-col");
    assert_eq!(wrapped["type"], "column");
    assert_eq!(wrapped["divider"]["width"], 1);
    assert_eq!(wrapped["divider"]["color"], "border");
    assert_eq!(wrapped["divider"]["hover"], "accent");
    assert_eq!(wrapped["divider"]["active"], "accent");

    assert_eq!(wrapped["children"][0]["id"], "main");
    assert_eq!(wrapped["children"][0]["content"]["tab"], "active");

    let coach = &wrapped["children"][1];
    assert_eq!(coach["id"], "coach-composer");
    assert_eq!(coach["type"], "block");
    assert_eq!(coach["size"]["px"], 216);
    assert_eq!(coach["min"], 34);
    assert_eq!(coach["max"], 420);
    assert_eq!(coach["background"], "surface");
    assert_eq!(coach["content"]["mod"], "coach-composer");

    // Missing main block fails cleanly
    let err = clone_main_to_main_coach(r#"{"id":"root","type":"row","children":[]}"#).unwrap_err();
    assert!(err.to_string().contains("main"));
}

#[test]
fn install_fails_with_start_herdr_once_when_main_layout_is_missing() {
    let app_home = TempDir::new().unwrap();
    let coach_home = TempDir::new().unwrap();

    let out = Command::new(bin_path())
        .args(["install", "--no-keys"])
        .env("HERDR_APP_HOME", app_home.path())
        .env("HERDR_COACH_HOME", coach_home.path())
        .output()
        .expect("run install");

    assert!(!out.status.success(), "install must fail when layouts/main.json is missing");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.to_lowercase().contains("start herdr once"),
        "error must instruct user to start Herdr once, got: {stderr}"
    );
}

#[cfg(unix)]
#[test]
fn install_no_keys_stages_atomically_leaves_keys_untouched_and_rolls_back_on_failure() {
    let sandbox = TempDir::new().unwrap();
    let app_home = sandbox.path().join("herdr-app");
    let coach_home = sandbox.path().join("herdr-coach");
    let bin_dir = sandbox.path().join("fake-bin");
    std::fs::create_dir_all(app_home.join("layouts")).unwrap();
    std::fs::create_dir_all(&bin_dir).unwrap();

    let main_path = app_home.join("layouts/main.json");
    let keys_path = app_home.join("keys.json");
    std::fs::write(&main_path, sample_main_layout()).unwrap();
    let original_keys = r#"{"custom":"keep-me-untouched"}"#;
    std::fs::write(&keys_path, original_keys).unwrap();

    let check_log = sandbox.path().join("check.log");
    let ok_herdr = write_fake_herdr_app(
        &bin_dir,
        "herdr-app-ok",
        &format!(
            r#"if [ "$1" = "check" ]; then
  echo "$2" >> "{}"
  exit 0
fi
exit 1"#,
            check_log.display()
        ),
    );

    // 1. Clean transactional install --no-keys
    let out = Command::new(bin_path())
        .args(["install", "--no-keys"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &ok_herdr)
        .output()
        .expect("run install");

    assert!(
        out.status.success(),
        "install --no-keys failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // Verify mods, install.js, main-coach.json, untouched main.json & keys.json
    assert!(app_home.join("mods/coach-composer/mod.json").exists());
    assert!(app_home.join("mods/coach-composer/main.js").exists());
    let install_js = std::fs::read_to_string(app_home.join("mods/coach-composer/install.js")).unwrap();
    assert!(install_js.contains("export const HOST_BIN ="));
    assert!(install_js.contains("export const WSL_BIN ="));
    assert!(app_home.join("mods/coach-lookup/mod.json").exists());
    assert!(app_home.join("mods/coach-lookup/main.js").exists());
    assert!(app_home.join("layouts/main-coach.json").exists());

    assert_eq!(std::fs::read_to_string(&main_path).unwrap(), sample_main_layout());
    assert_eq!(std::fs::read_to_string(&keys_path).unwrap(), original_keys);

    // Both mods checked via herdr-app check
    let checks = std::fs::read_to_string(&check_log).unwrap();
    assert!(checks.contains("coach-composer"));
    assert!(checks.contains("coach-lookup"));

    // Zero staging/backup leftovers inside appHome
    for entry in std::fs::read_dir(&app_home).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().to_string();
        assert!(!name.contains("stage") && !name.contains("backup") && !name.contains(".herdr-coach-tx"));
    }

    // 2. Forced failure rollback preserves pre-existing files byte-for-byte
    let sentinel_composer = "// SENTINEL_PREVIOUS_COMPOSER\n";
    let sentinel_layout = r#"{"sentinel":"keep-old-layout"}"#;
    std::fs::write(app_home.join("mods/coach-composer/main.js"), sentinel_composer).unwrap();
    std::fs::write(app_home.join("layouts/main-coach.json"), sentinel_layout).unwrap();

    let fail_herdr = write_fake_herdr_app(
        &bin_dir,
        "herdr-app-fail",
        r#"if [ "$1" = "check" ] && echo "$2" | grep -q "coach-lookup"; then
  echo "simulated herdr-app check failure" >&2
  exit 1
fi
exit 0"#,
    );

    let fail_out = Command::new(bin_path())
        .args(["install", "--no-keys"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fail_herdr)
        .output()
        .expect("run failing install");

    assert!(!fail_out.status.success(), "install must fail when herdr-app check fails");
    assert_eq!(
        std::fs::read_to_string(app_home.join("mods/coach-composer/main.js")).unwrap(),
        sentinel_composer,
        "rollback must restore pre-existing coach-composer/main.js"
    );
    assert_eq!(
        std::fs::read_to_string(app_home.join("layouts/main-coach.json")).unwrap(),
        sentinel_layout,
        "rollback must restore pre-existing layouts/main-coach.json"
    );
    assert_eq!(std::fs::read_to_string(&keys_path).unwrap(), original_keys);

    // 3. Forced failure rollback on fresh appHome leaves no partial mods or main-coach.json behind
    let fresh_app = sandbox.path().join("fresh-app");
    std::fs::create_dir_all(fresh_app.join("layouts")).unwrap();
    std::fs::write(fresh_app.join("layouts/main.json"), sample_main_layout()).unwrap();

    let fresh_fail = Command::new(bin_path())
        .args(["install", "--no-keys"])
        .env("HERDR_APP_HOME", &fresh_app)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fail_herdr)
        .output()
        .expect("run failing fresh install");

    assert!(!fresh_fail.status.success());
    assert!(!fresh_app.join("mods/coach-composer").exists());
    assert!(!fresh_app.join("mods/coach-lookup").exists());
    assert!(!fresh_app.join("layouts/main-coach.json").exists());
}

#[test]
fn install_no_keys_passes_real_herdr_app_check_when_available() {
    if herdr_coach::herdr::SystemHerdrAppRunner::find_binary().is_err() {
        // CI runners without herdr-app installed skip the live binary check.
        return;
    }

    let sandbox = TempDir::new().unwrap();
    let app_home = sandbox.path().join("herdr-app");
    let coach_home = sandbox.path().join("herdr-coach");
    std::fs::create_dir_all(app_home.join("layouts")).unwrap();
    std::fs::write(app_home.join("layouts/main.json"), sample_main_layout()).unwrap();
    let original_keys = r#"{"untouched":true}"#;
    std::fs::write(app_home.join("keys.json"), original_keys).unwrap();

    let out = Command::new(bin_path())
        .args(["install", "--no-keys"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env_remove("HERDR_APP_BIN")
        .output()
        .expect("run real install");

    assert!(
        out.status.success(),
        "real herdr-coach install --no-keys failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(app_home.join("keys.json")).unwrap(),
        original_keys
    );
    assert!(
        !coach_home.join("runtime.json").exists(),
        "herdr-app check must not launch the Companion Daemon (init() must stay check-safe)"
    );
}
