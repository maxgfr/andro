//! What andro may delete, and when it may call something a success.
//!
//! Every tool is a shell stand-in under a throwaway `--home`, and `HOME` is a
//! throwaway too: no emulator, no download, no real `~/.android`.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_andro");
const NONE_ATTACHED: &str = "devices) echo 'List of devices attached';;";
const ONLINE: &str = r"devices) printf 'List of devices attached\nemulator-5554\tdevice\n';; 'emu avd name') printf 'andro\nOK\n';;";
const BOOTED: &str = "'shell getprop sys.boot_completed') echo 1;; \
                      'shell cmd package list packages') echo package:android;;";

struct Sandbox {
    root: PathBuf,
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Sandbox {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("andro-safety-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("home")).unwrap();
        fs::create_dir_all(root.join("user")).unwrap();
        Self { root }
    }

    /// The andro home.
    fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    fn file(&self, path: &str) -> PathBuf {
        let p = self.root.join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, "precious").unwrap();
        p
    }

    fn tool(&self, path: &str, script: &str) {
        let p = self.home().join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// An adb that answers each command line with the matching `case` arm.
    fn adb(&self, arms: &str) {
        let count = self.root.join("adb-calls");
        self.tool(
            "sdk/platform-tools/adb",
            &format!(
                "echo \"$*\" >> '{}'\ncase \"$*\" in\n{arms}\nesac",
                count.display()
            ),
        );
    }

    /// Everything `up` needs to find in place, short of an AVD.
    fn provisioned(&self, avdmanager: &str) {
        self.tool("jdk/Contents/Home/bin/java", "exit 0");
        self.tool("sdk/emulator/emulator", "exit 0");
        self.tool("sdk/cmdline-tools/latest/bin/sdkmanager", "exit 0");
        self.tool("sdk/cmdline-tools/latest/bin/avdmanager", avdmanager);
        fs::create_dir_all(self.home().join("sdk").join(image())).unwrap();
    }

    fn avd(&self, device: &str) {
        fs::create_dir_all(self.home().join("avd/andro.avd")).unwrap();
        fs::write(self.home().join("avd/andro.ini"), "path=andro.avd\n").unwrap();
        fs::write(
            self.home().join("avd/andro.avd/config.ini"),
            format!("image.sysdir.1={}/\nhw.device.name={device}\n", image()),
        )
        .unwrap();
        self.file("home/avd/andro.avd/userdata-qemu.img.qcow2");
    }

    fn andro(&self, args: &[&str]) -> Output {
        Command::new(BIN)
            .arg("--home")
            .arg(self.home())
            .args(args)
            .env("HOME", self.root.join("user"))
            .current_dir(&self.root)
            .output()
            .expect("run andro")
    }

    /// Every path under the andro home.
    fn tree(&self) -> Vec<PathBuf> {
        fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
            for e in fs::read_dir(dir).unwrap().flatten() {
                out.push(e.path());
                if e.file_type().unwrap().is_dir() {
                    walk(&e.path(), out);
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.home(), &mut out);
        out.sort();
        out
    }
}

fn image() -> String {
    let abi = if std::env::consts::ARCH == "x86_64" {
        "x86_64"
    } else {
        "arm64-v8a"
    };
    format!("system-images/android-36/google_apis/{abi}")
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

// ---- what autoclean may delete ----------------------------------------------

#[test]
fn legacy_cleanup_needs_yes_and_keeps_what_is_not_andros() {
    let b = Sandbox::new("legacy");
    let key = b.file("user/.android/adbkey");
    let out = b.andro(&["autoclean", "--legacy"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("--yes"), "{}", text(&out));
    assert!(key.exists(), "deleted without --yes");
    b.andro(&["autoclean", "--legacy", "--dry-run", "--yes"]);
    assert!(key.exists(), "deleted by a dry run");

    let backup = b.file("user/.android/emu-backups/personal.txt");
    b.andro(&["autoclean", "--legacy", "--yes"]);
    assert!(backup.exists() && key.exists(), "a foreign entry is there");

    fs::remove_dir_all(b.root.join("user/.android/emu-backups")).unwrap();
    // A name of ours on something we never write.
    let dir = b.file("user/.android/userid/personal.txt");
    b.andro(&["autoclean", "--legacy", "--yes"]);
    assert!(dir.exists() && key.exists());

    fs::remove_dir_all(b.root.join("user/.android/userid")).unwrap();
    let out = b.andro(&["autoclean", "--legacy", "--yes"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(!key.exists(), "andro's own residue goes with --yes");
}

#[test]
fn legacy_cleanup_does_not_follow_a_symlink() {
    let b = Sandbox::new("legacy-link");
    let key = b.file("elsewhere/adbkey");
    symlink(b.root.join("elsewhere"), b.root.join("user/.android")).unwrap();
    b.andro(&["autoclean", "--legacy", "--yes"]);
    assert!(key.exists());
}

#[test]
fn autoclean_deletes_nothing_through_a_symlink() {
    let b = Sandbox::new("links");
    b.adb(NONE_ATTACHED);
    let outside = [
        b.file("elsewhere/avd/cache.img"),
        b.file("elsewhere/avd/multiinstance.lock"),
        b.file("elsewhere/avd/userdata-qemu.img.qcow2"),
        b.file("elsewhere/avd/snapshots/default/ram.bin"),
        b.file("elsewhere/tmp/work"),
        b.file("elsewhere/images/google_apis/arm64-v8a/system.img"),
        b.file("elsewhere/android/cache/x"),
    ];
    fs::write(
        b.root.join("elsewhere/avd/config.ini"),
        "image.sysdir.1=system-images/x\n",
    )
    .unwrap();
    for (to, from) in [
        ("elsewhere/avd", "home/avd/foreign.avd"),
        ("elsewhere/tmp", "home/tmp"),
        ("elsewhere/images", "home/sdk/system-images/android-30"),
        ("elsewhere/android", "home/home/.android"),
    ] {
        let from = b.root.join(from);
        fs::create_dir_all(from.parent().unwrap()).unwrap();
        symlink(b.root.join(to), from).unwrap();
    }
    let own = b.file("home/avd/andro.avd/cache.img");
    fs::write(
        b.home().join("avd/andro.avd/config.ini"),
        "image.sysdir.1=system-images/y\n",
    )
    .unwrap();
    for args in [
        &["autoclean"][..],
        &["autoclean", "--reset", "--yes"],
        &["autoclean", "--deep", "--yes"],
    ] {
        let out = b.andro(args);
        assert!(out.status.success(), "{}", text(&out));
        for f in &outside {
            assert!(f.exists(), "{args:?} deleted {}", f.display());
        }
    }
    assert!(!own.exists(), "andro's own cache still goes");
    assert!(b.home().join("tmp").is_symlink(), "the link itself stays");
}

#[test]
fn an_image_that_an_avd_may_use_is_not_pruned() {
    let b = Sandbox::new("images");
    b.adb(NONE_ATTACHED);
    let img = b.file("home/sdk/system-images/android-36/google_apis/arm64-v8a/system.img");
    // The emulator writes `key = value`; andro read that as "no image".
    let ini = b.home().join("avd/andro.avd/config.ini");
    fs::create_dir_all(ini.parent().unwrap()).unwrap();
    fs::write(
        &ini,
        "image.sysdir.1 = system-images/android-36/google_apis/arm64-v8a/\n",
    )
    .unwrap();
    let out = b.andro(&["autoclean", "--images", "--yes"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(img.exists(), "in use");

    fs::write(&ini, "hw.ramSize=2048\n").unwrap();
    let out = b.andro(&["autoclean", "--images", "--yes"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(img.exists(), "it may be in use");

    fs::write(&ini, "image.sysdir.1=system-images/other\n").unwrap();
    let out = b.andro(&["autoclean", "--images", "--yes"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(!img.exists(), "unused");
}

#[test]
fn dry_run_writes_nothing() {
    let b = Sandbox::new("dry-empty");
    let out = b.andro(&["autoclean", "--dry-run"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(b.tree(), Vec::<PathBuf>::new());

    // Nor may it start adb's server, which writes its key and its log.
    let b = Sandbox::new("dry-full");
    b.adb(NONE_ATTACHED);
    b.avd("pixel");
    b.file("home/tmp/leftover");
    let before = b.tree();
    let out = b.andro(&["autoclean", "--deep", "--legacy", "--dry-run"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("would remove"), "{}", text(&out));
    assert_eq!(b.tree(), before);
    assert!(!b.root.join("adb-calls").exists(), "adb was started");
}

#[test]
fn autoclean_does_not_claim_what_it_could_not_remove() {
    let b = Sandbox::new("denied");
    b.adb(NONE_ATTACHED);
    let kept = b.file("home/avd/andro.avd/cache.img");
    let dir = kept.parent().unwrap();
    fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
    let out = b.andro(&["autoclean"]);
    let removed = !kept.exists(); // root ignores the mode
    fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
    if !removed {
        assert_eq!(out.status.code(), Some(1), "{}", text(&out));
        assert!(text(&out).contains("cache.img: remove"), "{}", text(&out));
    }
}

#[test]
fn a_home_andro_never_set_up_is_refused() {
    let b = Sandbox::new("foreign");
    let thesis = b.file("home/thesis.txt");
    let tmp = b.file("home/tmp/mine");
    for args in [&["clean", "--yes"][..], &["autoclean"]] {
        let out = b.andro(args);
        assert_eq!(out.status.code(), Some(1), "{}", text(&out));
        assert!(thesis.exists() && tmp.exists(), "{args:?}");
    }
    // With its SDK there, the same stray file no longer stops `clean`.
    b.adb(NONE_ATTACHED);
    let out = b.andro(&["clean", "--yes"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(!b.home().exists());
}

#[test]
fn clean_does_not_say_removed_for_a_link() {
    let b = Sandbox::new("home-link");
    let kept = b.file("disk/sdk/x");
    fs::remove_dir(b.home()).unwrap();
    symlink(b.root.join("disk"), b.home()).unwrap();
    let out = b.andro(&["clean", "--yes"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(kept.exists() && b.home().is_symlink());
}

// ---- the emulator must be known to be stopped --------------------------------

#[test]
fn an_unusable_or_unknown_emulator_blocks_every_deletion() {
    for (name, devices, status) in [
        (
            "offline",
            r"devices) printf 'List of devices attached\nemulator-5554\toffline\n';;",
            2,
        ),
        (
            "dead-adb",
            "devices) echo 'cannot connect' >&2; exit 1;;",
            1,
        ),
        ("silent-adb", "devices) exit 0;;", 1),
    ] {
        let b = Sandbox::new(name);
        b.adb(&format!("{devices} *) exit 1;;"));
        b.avd("pixel");
        let lock = b.file("home/avd/andro.avd/multiinstance.lock");
        let data = b.home().join("avd/andro.avd/userdata-qemu.img.qcow2");
        let out = b.andro(&["status"]);
        assert_eq!(out.status.code(), Some(status), "{name}: {}", text(&out));
        let out = b.andro(&["autoclean", "--reset", "--yes"]);
        assert_eq!(out.status.code(), Some(1), "{name}: {}", text(&out));
        assert!(lock.exists() && data.exists(), "{name}: autoclean deleted");
        if name != "offline" {
            for args in [&["stop"][..], &["clean", "--yes"]] {
                let out = b.andro(args);
                assert_eq!(out.status.code(), Some(1), "{name}: {}", text(&out));
                assert!(data.exists(), "{name}: {args:?} deleted");
            }
        }
    }
}

/// adb's server may have just started and not have found the emulator yet.
#[test]
fn a_live_emulator_process_blocks_cleanup_when_adb_lists_none() {
    let b = Sandbox::new("process");
    b.adb(NONE_ATTACHED);
    let lock = b.file("home/avd/andro.avd/hardware-qemu.ini.lock");
    b.tool("sdk/emulator/qemu-stand-in", "read _");
    let mut child = Command::new(b.home().join("sdk/emulator/qemu-stand-in"))
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let runs: Vec<_> = ["\n", "\0", ""]
        .map(|end| {
            fs::write(&lock, format!("{}{end}", child.id())).unwrap();
            let real = b.andro(&["autoclean"]);
            let dry = b.andro(&["autoclean", "--dry-run"]);
            (end, real, dry, lock.exists())
        })
        .into();
    child.kill().unwrap();
    child.wait().unwrap();
    for (end, real, dry, kept) in runs {
        assert_eq!(real.status.code(), Some(1), "{end:?}: {}", text(&real));
        assert_eq!(dry.status.code(), Some(1), "{end:?}: {}", text(&dry));
        assert!(kept, "{end:?}");
    }
    // The same lock after a crash is stale.
    let out = b.andro(&["autoclean"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(!lock.exists());
}

#[test]
fn stop_and_clean_fail_when_adb_stops_answering() {
    let b = Sandbox::new("stop");
    let once = r#"devices) [ -e "$0.asked" ] && exit 1; : > "$0.asked"
printf 'List of devices attached\nemulator-5554\tdevice\n';; *) exit 1;;"#;
    b.adb(once);
    let out = b.andro(&["stop"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(!text(&out).contains("⏹"), "{}", text(&out));

    fs::remove_file(b.home().join("sdk/platform-tools/adb.asked")).unwrap();
    let out = b.andro(&["clean", "--yes"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(b.home().join("sdk").exists());
}

#[test]
fn stop_and_clean_still_succeed_when_the_emulator_goes() {
    let b = Sandbox::new("stop-ok");
    b.adb(
        r#"devices) echo 'List of devices attached'; [ -e "$0.killed" ] || printf 'emulator-5554\tdevice\n';;
'emu kill') : > "$0.killed";;"#,
    );
    let out = b.andro(&["stop"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("emulator stopped"));
    fs::remove_file(b.home().join("sdk/platform-tools/adb.killed")).unwrap();
    let out = b.andro(&["clean", "--yes"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(!b.home().exists());
}

// ---- replacing an AVD ---------------------------------------------------------

/// Refuses an unknown device; otherwise writes the AVD andro asked for.
const AVDMANAGER: &str = r#"[ "$1" = create ] || { rm -rf "$ANDROID_AVD_HOME"/andro.*; exit 0; }
[ "$8" = typo ] && { echo 'Error: device not found' >&2; exit 1; }
[ "$8" = half ] && { mkdir "$ANDROID_AVD_HOME/andro.avd"; exit 1; }
[ "$8" = liar ] && exit 0
[ -e "$ANDROID_AVD_HOME/andro.avd" ] && { echo 'Error: in the way' >&2; exit 1; }
mkdir "$ANDROID_AVD_HOME/andro.avd"
echo path=x > "$ANDROID_AVD_HOME/andro.ini"
printf 'image.sysdir.1=%s\nhw.device.name=%s\n' "$(echo "$6" | tr ';' /)" "$8" > "$ANDROID_AVD_HOME/andro.avd/config.ini""#;

#[test]
fn a_failed_replacement_keeps_the_avd() {
    let b = Sandbox::new("replace-fail");
    b.adb(&format!("{NONE_ATTACHED} *) exit 1;;"));
    b.provisioned(AVDMANAGER);
    b.avd("pixel");
    let before = b.tree().len();
    for device in ["typo", "half", "liar"] {
        let out = b.andro(&["--device", device, "up"]);
        assert_eq!(out.status.code(), Some(1), "{}", text(&out));
        let kept = b.home().join("avd/andro.avd/userdata-qemu.img.qcow2");
        assert_eq!(
            fs::read_to_string(kept).unwrap_or_default(),
            "precious",
            "{device}: {}",
            text(&out)
        );
        let config = fs::read_to_string(b.home().join("avd/andro.avd/config.ini")).unwrap();
        assert!(config.contains("=pixel\n"), "{config}");
        assert!(b.home().join("avd/andro.ini").exists());
        assert!(!b.home().join("avd/andro.avd.previous").exists());
    }
    // Only andro's own working directories were added.
    assert!(b.tree().len() <= before + 3, "{:?}", b.tree());
}

#[test]
fn a_replacement_that_works_takes_the_place_of_the_old_avd() {
    let b = Sandbox::new("replace-ok");
    // Attached and booted once the AVD is the new one, so `up` has nothing to boot.
    b.adb(&format!(
        "'emu avd name') exit 1;; {} {BOOTED}",
        r"devices) echo 'List of devices attached';;"
    ));
    b.provisioned(AVDMANAGER);
    b.avd("pixel");
    let out = b.andro(&["--device", "pixel_7", "up"]);
    assert!(out.status.success(), "{}", text(&out));
    let config = fs::read_to_string(b.home().join("avd/andro.avd/config.ini")).unwrap();
    assert!(config.contains("=pixel_7\n"), "{config}");
    let left: Vec<_> = b
        .tree()
        .into_iter()
        .filter(|p| {
            let p = p.to_string_lossy();
            p.contains("previous") || p.contains("old-avd") || p.contains("userdata")
        })
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn an_interrupted_replacement_is_undone() {
    let b = Sandbox::new("replace-cut");
    b.adb(&format!(
        "{NONE_ATTACHED} 'emu avd name') exit 1;; {BOOTED}"
    ));
    b.provisioned(AVDMANAGER);
    b.avd("pixel");
    let avd = b.home().join("avd");
    fs::rename(avd.join("andro.avd"), avd.join("andro.avd.previous")).unwrap();
    fs::rename(avd.join("andro.ini"), avd.join("andro.ini.previous")).unwrap();
    fs::create_dir(avd.join("andro.avd")).unwrap();
    let out = b.andro(&["up"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(avd.join("andro.avd/userdata-qemu.img.qcow2").exists());
    assert!(avd.join("andro.ini").exists());
    assert!(!avd.join("andro.avd.previous").exists());

    // Cut between the two renames: the directory in place is still the old one.
    fs::rename(avd.join("andro.ini"), avd.join("andro.ini.previous")).unwrap();
    let out = b.andro(&["up"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(avd.join("andro.avd/userdata-qemu.img.qcow2").exists());
}

// ---- successes that must be earned ---------------------------------------------

#[test]
fn a_bad_capture_keeps_the_previous_file() {
    let b = Sandbox::new("screenshot");
    let shot = b.file("screenshot.png");
    let clip = b.file("recording.mp4");
    for arm in [
        "exit 0",
        r"printf '\211PNG\r\n\032\ncut short'",
        "echo 'error: closed'",
    ] {
        b.adb(&format!("'exec-out screencap -p') {arm};;"));
        let out = b.andro(&["screenshot"]);
        assert_eq!(out.status.code(), Some(1), "{arm}: {}", text(&out));
        assert_eq!(fs::read_to_string(&shot).unwrap(), "precious", "{arm}");
    }
    for arm in [": > \"$3\"", "echo x > \"$3\"; exit 1"] {
        b.adb(&format!("pull*) {arm};;"));
        let out = b.andro(&["record", "--time", "1"]);
        assert_eq!(out.status.code(), Some(1), "{arm}: {}", text(&out));
        assert_eq!(fs::read_to_string(&clip).unwrap(), "precious", "{arm}");
    }
    b.adb(
        r#"'exec-out screencap -p') printf '\211PNG\r\n\032\n....IEND\256\102\140\202';;
pull*) echo clip > "$3";;"#,
    );
    let out = b.andro(&["screenshot"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(fs::read(&shot).unwrap().starts_with(b"\x89PNG"));
    let out = b.andro(&["screenshot", "/dev/stdout"]);
    assert!(out.stdout.starts_with(b"\x89PNG"), "{}", text(&out));
    let out = b.andro(&["record", "--time", "1"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(fs::read_to_string(&clip).unwrap(), "clip\n");
    let left: Vec<_> = fs::read_dir(&b.root)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".part"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn run_never_launches_a_package_it_guessed() {
    let b = Sandbox::new("run");
    let apk = b.file("app.apk");
    let apk = apk.to_str().unwrap();
    // The first listing fails, the second names an app that was already there.
    let listing = r#"'shell pm list packages -3') [ -e "$0.asked" ] || { : > "$0.asked"; exit 1; }
echo package:com.existing; echo package:com.new;;
install*) echo Success;;
*resolve-activity*com.existing*) echo com.existing/.Main;;
*resolve-activity*com.new*) echo com.new/.Main;;"#;
    let dumpsys = "'shell dumpsys package packages') printf 'Package [com.existing] (1):\\n\
                   lastUpdateTime=2026-01-01 00:00:00\\nPackage [com.new] (2):\\n\
                   lastUpdateTime=2026-12-01 00:00:00\\n';;";
    let asked = b.home().join("sdk/platform-tools/adb.asked");
    let calls = b.root.join("adb-calls");

    let base = format!("{ONLINE} {BOOTED} {listing}");
    b.provisioned("exit 0");
    b.avd("pixel");
    b.adb(&base);
    let out = b.andro(&["run", apk]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    let log = fs::read_to_string(&calls).unwrap();
    assert!(!log.contains("am start"), "{log}");
    assert!(!text(&out).contains("com.existing"), "{}", text(&out));

    // Without a launch the install is all there is to report.
    fs::remove_file(&asked).unwrap();
    let out = b.andro(&["install", apk]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("installed app.apk"), "{}", text(&out));

    // The time of the update tells them apart.
    fs::remove_file(&asked).unwrap();
    b.adb(&format!("{base} {dumpsys}"));
    let out = b.andro(&["run", apk]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("com.new launched"), "{}", text(&out));
}

#[test]
fn a_refused_install_or_uninstall_is_a_failure() {
    let b = Sandbox::new("refused");
    let apk = b.file("app.apk");
    b.provisioned("exit 0");
    b.avd("pixel");
    b.adb(&format!(
        "{ONLINE} {BOOTED} install*|uninstall*) echo 'Failure [DELETE_FAILED]';;"
    ));
    for args in [
        &["uninstall", "com.x"][..],
        &["install", apk.to_str().unwrap()],
    ] {
        let out = b.andro(args);
        assert_eq!(out.status.code(), Some(1), "{}", text(&out));
        assert!(text(&out).contains("DELETE_FAILED"), "{}", text(&out));
    }
}

#[test]
fn a_crashed_test_run_fails() {
    let b = Sandbox::new("test");
    b.adb(
        "*instrument*) echo 'INSTRUMENTATION_RESULT: shortMsg=Process crashed.'; \
         echo 'INSTRUMENTATION_CODE: 0';;",
    );
    let out = b.andro(&["test", "com.x"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("Process crashed."), "{}", text(&out));
    b.adb("*instrument*) echo 'OK (3 tests)';;");
    let out = b.andro(&["test", "com.x"]);
    assert!(out.status.success(), "{}", text(&out));
}

#[test]
fn wait_gives_up_when_package_manager_never_answers() {
    let b = Sandbox::new("wait");
    b.adb(&format!(
        "{ONLINE} 'shell getprop sys.boot_completed') echo 1;; *) exit 1;;"
    ));
    let start = Instant::now();
    let out = b.andro(&["wait", "--timeout", "1"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(
        text(&out).contains("did not become ready"),
        "{}",
        text(&out)
    );
    assert!(start.elapsed() < Duration::from_secs(20));
    let out = b.andro(&["wait", "--timeout", "1", "--boot-only"]);
    assert!(out.status.success(), "{}", text(&out));
}

#[test]
fn the_readme_configuration_works_as_printed() {
    let b = Sandbox::new("readme");
    let readme = include_str!("../README.md");
    let toml = readme
        .split("```toml\n")
        .nth(1)
        .and_then(|t| t.split("```").next())
        .expect("a toml example");
    fs::write(b.home().join("config.toml"), toml).unwrap();
    let out = b.andro(&["doctor"]);
    assert!(out.status.success(), "{}", text(&out));
    let shown = text(&out);
    assert!(
        shown.contains("system-images;android-34;android-tv;"),
        "{shown}"
    );
    assert!(shown.contains("device: tv_4k"), "{shown}");
}
