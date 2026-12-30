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
/// Lists the emulator once andro has started it (see `EMULATOR`).
const ONCE_STARTED: &str = r"devices) echo 'List of devices attached'; [ ! -e started ] || printf 'emulator-5554\tdevice\n';;";
/// An emulator that attaches at once. Every tool runs in the sandbox root.
const EMULATOR: &str = ": > started";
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

    /// An adb that answers each command line with the matching `case` arm. andro
    /// downloads its JDK before any SDK, so a home with an adb has one.
    fn adb(&self, arms: &str) {
        fs::create_dir_all(self.home().join("jdk")).unwrap();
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
        self.tool("sdk/emulator/emulator", EMULATOR);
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
            .env_remove("ANDROID_SERIAL")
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
fn an_image_of_an_avd_set_aside_is_not_pruned() {
    let b = Sandbox::new("images-aside");
    b.adb(NONE_ATTACHED);
    let img = b.file(&format!("home/sdk/{}/system.img", image()));
    b.avd("pixel");
    // As a change of device leaves it when it is stopped half way.
    for (from, to) in [
        ("andro.ini", "andro.ini.previous"),
        ("andro.avd", "andro.avd.previous"),
    ] {
        let avds = b.home().join("avd");
        fs::rename(avds.join(from), avds.join(to)).unwrap();
    }
    let out = b.andro(&["autoclean", "--images", "--yes"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(img.exists(), "the next `up` puts that AVD back");
}

#[test]
fn an_avd_folder_that_cannot_be_read_is_not_an_empty_one() {
    let b = Sandbox::new("images-unread");
    b.adb(NONE_ATTACHED);
    let img = b.file(&format!("home/sdk/{}/system.img", image()));
    b.avd("pixel");
    let avds = b.home().join("avd");
    // Its content can still be reached, not listed.
    fs::set_permissions(&avds, fs::Permissions::from_mode(0o311)).unwrap();
    // The superuser of a CI container reads it all the same.
    let unreadable = fs::read_dir(&avds).is_err();
    let out = b.andro(&["autoclean", "--images", "--yes"]);
    fs::set_permissions(&avds, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(img.exists(), "in use");
    if unreadable {
        assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    }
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
fn a_home_with_the_sdk_or_the_avds_of_another_program_is_refused() {
    // `~/Library/Android` holds the SDK of Android Studio, `~/.android` its AVDs.
    for theirs in ["sdk/platforms/android.jar", "avd/Pixel.avd/cache.img"] {
        let b = Sandbox::new("studio");
        let kept = b.file(&format!("home/{theirs}"));
        for args in [&["clean", "--yes"][..], &["autoclean", "--deep", "--yes"]] {
            let out = b.andro(args);
            assert!(kept.exists(), "{args:?} deleted {theirs}: {}", text(&out));
            assert_eq!(out.status.code(), Some(1), "{}", text(&out));
        }
    }
}

#[test]
fn a_first_run_cut_short_can_be_cleaned() {
    let b = Sandbox::new("cut-first-run");
    b.file("home/tmp/jdk.tar.gz.part");
    b.file("home/config.toml");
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
    let until_killed = r#"devices) [ -e "$0.killed" ] && exit 1
printf 'List of devices attached\nemulator-5554\tdevice\n';;
'emu kill') : > "$0.killed"; exit 1;; *) exit 1;;"#;
    b.adb(until_killed);
    let out = b.andro(&["stop"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(!text(&out).contains("⏹"), "{}", text(&out));

    fs::remove_file(b.home().join("sdk/platform-tools/adb.killed")).unwrap();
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
    b.adb(&format!("'emu avd name') exit 1;; {ONCE_STARTED} {BOOTED}"));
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
fn a_reset_reaches_the_avd_that_a_cut_replacement_left_aside() {
    let b = Sandbox::new("reset-aside");
    b.adb(&format!("{ONCE_STARTED} 'emu avd name') exit 1;; {BOOTED}"));
    b.provisioned(AVDMANAGER);
    b.avd("pixel");
    let avd = b.home().join("avd");
    fs::rename(avd.join("andro.avd"), avd.join("andro.avd.previous")).unwrap();
    fs::rename(avd.join("andro.ini"), avd.join("andro.ini.previous")).unwrap();
    let out = b.andro(&["autoclean", "--reset", "--yes"]);
    assert!(out.status.success(), "{}", text(&out));
    // `up` puts that AVD back: its old data must not come with it.
    let out = b.andro(&["up"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(avd.join("andro.avd/config.ini").exists());
    assert!(!avd.join("andro.avd/userdata-qemu.img.qcow2").exists());
}

#[test]
fn an_interrupted_replacement_is_undone() {
    let b = Sandbox::new("replace-cut");
    b.adb(&format!("{ONCE_STARTED} 'emu avd name') exit 1;; {BOOTED}"));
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
    let _ = fs::remove_file(b.root.join("started"));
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
fn a_jdk_cut_while_it_is_unpacked_is_not_taken_for_a_whole_one() {
    let b = Sandbox::new("jdk-cut");
    let top = b.root.join("jdk-17/Contents/Home");
    fs::create_dir_all(top.join("bin")).unwrap();
    fs::create_dir_all(top.join("lib")).unwrap();
    fs::write(top.join("bin/java"), "#!/bin/sh\n").unwrap();
    // Does not compress, so half of the archive holds `java` but not all of it.
    let mut x = 1u32;
    let modules: Vec<u8> = std::iter::repeat_with(|| {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        x as u8
    })
    .take(500_000)
    .collect();
    fs::write(top.join("lib/modules"), &modules).unwrap();
    let archive = b.root.join("jdk.tar.gz");
    let made = Command::new("tar")
        .arg("-czf")
        .arg(&archive)
        .arg("-C")
        .arg(&b.root)
        .args([
            "jdk-17/Contents/Home/bin/java",
            "jdk-17/Contents/Home/lib/modules",
        ])
        .status()
        .unwrap();
    assert!(made.success());

    // A curl that serves the archive for the JDK, and nothing else.
    b.tool(
        "../bin/curl",
        &format!(
            "for dest; do case $prev in -o) out=$dest;; esac; prev=$dest; done\n\
             case $prev in *adoptium*) cp '{}' \"$out\";; *) exit 22;; esac",
            archive.display()
        ),
    );
    let path = format!(
        "{}:{}",
        b.root.join("bin").display(),
        std::env::var("PATH").unwrap()
    );
    let up = || {
        Command::new(BIN)
            .arg("--home")
            .arg(b.home())
            .arg("up")
            .env("HOME", b.root.join("user"))
            .env("PATH", &path)
            .env_remove("ANDROID_SERIAL")
            .output()
            .expect("run andro")
    };
    let whole = fs::read(&archive).unwrap();
    fs::write(&archive, &whole[..whole.len() / 2]).unwrap();
    assert!(text(&up()).contains("extract JDK failed"));

    fs::write(&archive, &whole).unwrap();
    let out = up(); // stops after the JDK: there is no SDK to download
    let unpacked = b.home().join("jdk/Contents/Home");
    assert!(unpacked.join("bin/java").exists(), "{}", text(&out));
    let got = fs::read(unpacked.join("lib/modules")).unwrap();
    assert!(got == modules, "half a JDK was kept: {}", text(&out));
}

#[test]
fn an_api_level_that_is_not_a_number_is_refused() {
    let b = Sandbox::new("api");
    let doctor = |api: &str| {
        Command::new(BIN)
            .arg("--home")
            .arg(b.home())
            .arg("doctor")
            .env("HOME", b.root.join("user"))
            .env("ANDRO_API", api)
            .output()
            .expect("run andro")
    };
    // It fell back to 36, and `up` then replaced the AVD of the level meant.
    let out = doctor("android-34");
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("ANDRO_API"), "{}", text(&out));
    assert!(text(&doctor("34")).contains("system-images;android-34;"));
    assert!(text(&doctor("")).contains("system-images;android-36;"));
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

// ---- which device a command reaches --------------------------------------------

const PHONE: &str = "R58M123ABC";
const EMU: &str = "emulator-5554";

impl Sandbox {
    /// An adb that takes a serial like the real one: `ANDROID_SERIAL`, else the only
    /// device (the only emulator for `emu`). `calls` gets what reached a device, as
    /// `serial|command line`. `devices` is the list; `next-devices` replaces it once
    /// it has been read.
    fn fleet(&self, devices: &[(&str, &str)]) {
        self.attach("devices", devices);
        fs::create_dir_all(self.home().join("jdk")).unwrap();
        fs::write(self.root.join("avd-name"), "andro\nOK\n").unwrap();
        self.tool(
            "sdk/platform-tools/adb",
            r#"if [ "$1" = devices ]; then
  cat devices; [ ! -e next-devices ] || mv next-devices devices; exit 0
fi
all=$(cut -sf1 devices)
[ "$1" != emu ] || all=$(printf '%s\n' "$all" | grep '^emulator-')
at=${ANDROID_SERIAL:-$all}
case "$at" in ''|*'
'*) echo 'adb: no device, or more than one' >&2; exit 1;; esac
printf '%s\n' "$all" | grep -qxF -- "$at" || { echo "adb: device '$at' not found" >&2; exit 1; }
echo "$at|$*" >> calls
case "$*" in
'emu avd name') cat avd-name;;
'emu kill') grep -vF "$at	" devices > left; mv left devices;;
'shell getprop sys.boot_completed') echo 1;;
'shell cmd package list packages'|'shell pm list packages'*) echo package:com.x;;
'shell cmd package resolve-activity'*) echo com.x/.Main;;
'shell pm clear'*) echo Success;;
'shell pidof'*) echo 7;;
'shell dumpsys package packages') printf 'Package [com.x] (1):\nlastUpdateTime=2026-01-01 00:00:00\n';;
*instrument*) echo 'OK (1 test)';;
'exec-out screencap -p') printf '\211PNG\r\n\032\n....IEND\256\102\140\202';;
pull*) echo clip > "$3";;
esac"#,
        );
    }

    fn attach(&self, file: &str, devices: &[(&str, &str)]) {
        let mut list = "List of devices attached\n".to_string();
        for (serial, state) in devices {
            list += &format!("{serial}\t{state}\n");
        }
        fs::write(self.root.join(file), list).unwrap();
    }

    fn andro_env(&self, serial: &str, args: &[&str]) -> Output {
        Command::new(BIN)
            .arg("--home")
            .arg(self.home())
            .args(args)
            .env("HOME", self.root.join("user"))
            .env("ANDROID_SERIAL", serial)
            .current_dir(&self.root)
            .output()
            .expect("run andro")
    }

    /// What reached a device since the last time.
    fn calls(&self) -> Vec<String> {
        let path = self.root.join("calls");
        let text = fs::read_to_string(&path).unwrap_or_default();
        let _ = fs::remove_file(path);
        text.lines().map(str::to_string).collect()
    }
}

/// Every command that acts on whatever device is attached.
const DEVICE_COMMANDS: [&[&str]; 14] = [
    &["uninstall", "com.x"],
    &["clear", "com.x"],
    &["list"],
    &["open", "myapp://x"],
    &["screenshot"],
    &["record", "--time", "1"],
    &["shell", "id"],
    &["applog", "com.x"],
    &["logcat", "--dump"],
    &["logcat", "--clear"],
    &["push", "devices", "/sdcard/x"],
    &["pull", "/sdcard/x", "pulled"],
    &["reverse", "8081"],
    &["test", "com.x"],
];

fn only_reached(calls: &[String], serial: &str) -> bool {
    !calls.is_empty() && calls.iter().all(|c| c.starts_with(&format!("{serial}|")))
}

#[test]
fn several_devices_and_no_choice_stop_every_command() {
    let b = Sandbox::new("several");
    // One that cannot be used counts: it may be the one the user means.
    for state in ["device", "offline", "unauthorized"] {
        b.fleet(&[(EMU, "device"), (PHONE, state)]);
        for args in DEVICE_COMMANDS {
            let out = b.andro(args);
            assert_eq!(out.status.code(), Some(1), "{args:?}: {}", text(&out));
            for word in [EMU, PHONE, state, "-s <serial>", "ANDROID_SERIAL"] {
                assert!(text(&out).contains(word), "{args:?}: {}", text(&out));
            }
            assert_eq!(b.calls(), Vec::<String>::new(), "{args:?}");
        }
    }
}

#[test]
fn a_named_device_gets_every_command_and_no_other_does() {
    let b = Sandbox::new("named");
    b.fleet(&[(EMU, "device"), (PHONE, "device")]);
    b.file("app.apk");
    b.file("app.aab");
    b.file("home/bundletool.jar");
    // bundletool finds the device by itself, with the same variable.
    b.tool(
        "jdk/Contents/Home/bin/java",
        r#"echo "$ANDROID_SERIAL|$3" >> calls
[ "$3" != extract-apks ] || for a; do case "$a" in --output-dir=*) : > "${a#*=}/base.apk";; esac; done"#,
    );
    // Nothing is provisioned here: a named device is there already.
    let ready: [&[&str]; 6] = [
        &["run", "app.apk"],
        &["install", "app.apk"],
        &["install", "app.aab"],
        &["launch", "com.x"],
        &["wait", "--timeout", "1"],
        &["up"],
    ];
    for args in DEVICE_COMMANDS.into_iter().chain(ready) {
        let named = [&["-s", PHONE][..], args].concat();
        let out = b.andro(&named);
        assert!(out.status.success(), "{named:?}: {}", text(&out));
        let calls = b.calls();
        assert!(only_reached(&calls, PHONE), "{named:?}: {calls:?}");

        let out = b.andro_env(PHONE, args);
        assert!(out.status.success(), "{args:?}: {}", text(&out));
        let calls = b.calls();
        assert!(only_reached(&calls, PHONE), "{args:?}: {calls:?}");
    }
    // The option wins, wherever it is; an empty variable is no choice.
    b.andro_env(PHONE, &["clear", "com.x", "--serial", EMU]);
    assert!(only_reached(&b.calls(), EMU));
    let out = b.andro_env("", &["clear", "com.x"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    // After the first word of a device command line, `-s` belongs to that command.
    b.andro(&["-s", EMU, "shell", "getprop", "-s", "x"]);
    assert_eq!(b.calls(), [format!("{EMU}|shell getprop -s x")]);
}

#[test]
fn a_serial_can_be_an_address_or_an_mdns_name() {
    let b = Sandbox::new("shapes");
    for serial in [
        "192.168.1.5:5555",
        "[fe80::1]:5555",
        "adb-R58M-vWgJpq (2)._adb-tls-connect._tcp",
        "x;touch owned;$(touch owned)'\"`",
    ] {
        b.fleet(&[(EMU, "device"), (serial, "device")]);
        for args in [&["clear", "com.x"][..], &["shell", "id"]] {
            let out = b.andro(&[&["-s", serial][..], args].concat());
            assert!(out.status.success(), "{serial}: {}", text(&out));
            let calls = b.calls();
            assert!(only_reached(&calls, serial), "{serial}: {calls:?}");
        }
        assert!(!b.root.join("owned").exists());
    }
}

#[test]
fn a_device_that_cannot_be_used_is_refused_before_anything() {
    let b = Sandbox::new("unusable");
    b.file("app.apk");
    b.fleet(&[
        ("emulator-5554", "device"),
        ("emulator-5556", "offline"),
        ("R58M1", "unauthorized"),
        ("twin", "device"),
        ("twin", "device"),
    ]);
    for serial in ["emulator-5556", "emulator-5558", "R58M1", "R58", "twin", ""] {
        for args in [
            &["clear", "com.x"][..],
            &["uninstall", "com.x"],
            &["list"],
            &["run", "app.apk"],
            &["up"],
            &["status"],
            &["stop"],
            &["clean", "--yes"],
        ] {
            let mut outs = vec![b.andro(&[&["-s", serial][..], args].concat())];
            if !serial.is_empty() {
                outs.push(b.andro_env(serial, args));
            }
            for out in outs {
                assert_eq!(
                    out.status.code(),
                    Some(1),
                    "{serial} {args:?}: {}",
                    text(&out)
                );
                assert!(text(&out).contains(serial), "{args:?}: {}", text(&out));
            }
            assert_eq!(b.calls(), Vec::<String>::new(), "{serial} {args:?}");
            assert!(b.home().join("sdk").exists());
        }
    }
    // An empty `-s "$UNSET"` does not fall back to the only device either.
    b.fleet(&[(PHONE, "device")]);
    let out = b.andro(&["-s", "", "clear", "com.x"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert_eq!(b.calls(), Vec::<String>::new());
}

#[test]
fn wait_waits_for_a_named_device_and_for_no_other() {
    let b = Sandbox::new("named-wait");
    b.fleet(&[(EMU, "device")]);
    let out = b.andro(&["-s", PHONE, "wait", "--timeout", "1"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains(PHONE), "{}", text(&out));
    assert_eq!(b.calls(), Vec::<String>::new());

    std::thread::scope(|s| {
        s.spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(500));
            b.attach("devices", &[(EMU, "device"), (PHONE, "device")]);
        });
        let out = b.andro(&["-s", PHONE, "wait", "--timeout", "30"]);
        assert!(out.status.success(), "{}", text(&out));
    });
    assert!(only_reached(&b.calls(), PHONE));
}

/// The only device may change between the check and the command.
#[test]
fn a_device_that_takes_the_place_of_the_chosen_one_is_not_reached() {
    let b = Sandbox::new("swap");
    b.fleet(&[(EMU, "device")]);
    b.attach("next-devices", &[(PHONE, "device")]);
    let out = b.andro(&["clear", "com.x"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert_eq!(b.calls(), Vec::<String>::new());
}

#[test]
fn a_device_that_comes_late_loses_nothing() {
    let b = Sandbox::new("late");
    for args in [["clear", "com.x"], ["uninstall", "com.x"]] {
        b.fleet(&[]);
        b.attach("next-devices", &[(PHONE, "device")]);
        let out = b.andro(&args);
        assert_eq!(out.status.code(), Some(1), "{}", text(&out));
        assert!(text(&out).contains("no device"), "{}", text(&out));
        assert_eq!(b.calls(), Vec::<String>::new(), "{args:?}");
    }
}

/// adb's server may have just started: the phone is listed, the emulator not yet.
#[test]
fn a_phone_does_not_stand_in_for_an_emulator_that_runs() {
    let b = Sandbox::new("stand-in");
    b.fleet(&[(PHONE, "device")]);
    let lock = b.file("home/avd/andro.avd/hardware-qemu.ini.lock");
    b.tool("sdk/emulator/qemu-stand-in", "read _");
    let mut child = Command::new(b.home().join("sdk/emulator/qemu-stand-in"))
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    fs::write(&lock, child.id().to_string()).unwrap();
    let clear = b.andro(&["clear", "com.x"]);
    let calls = b.calls();
    let status = b.andro(&["status"]);
    let asked = b.calls();
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(clear.status.code(), Some(1), "{}", text(&clear));
    assert_eq!(calls, Vec::<String>::new());
    // There, but not booted as far as anyone knows.
    assert_eq!(status.status.code(), Some(2), "{}", text(&status));
    assert_eq!(asked, Vec::<String>::new());
}

#[test]
fn run_boots_the_emulator_next_to_a_phone() {
    let b = Sandbox::new("beside");
    b.file("app.apk");
    b.fleet(&[(PHONE, "device")]);
    b.provisioned("exit 0");
    b.avd("pixel");
    b.tool(
        "sdk/emulator/emulator",
        r"printf 'emulator-5554\tdevice\n' >> devices",
    );
    // First with the emulator to boot, then with both attached.
    for _ in 0..2 {
        let out = b.andro(&["run", "app.apk"]);
        assert!(out.status.success(), "{}", text(&out));
        let calls = b.calls();
        assert!(only_reached(&calls, EMU), "{calls:?}");
        assert!(calls.iter().any(|c| c.contains("|install ")), "{calls:?}");
    }
}

#[test]
fn a_phone_does_not_blur_what_is_known_of_the_emulator() {
    let b = Sandbox::new("lifecycle");
    b.fleet(&[(PHONE, "device"), (EMU, "device")]);
    let out = b.andro(&["status"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let out = b.andro(&["wait", "--timeout", "1"]);
    assert!(out.status.success(), "{}", text(&out));
    let calls = b.calls();
    assert!(only_reached(&calls, EMU), "{calls:?}");

    for args in [&["status"][..], &["stop"], &["clean", "--yes"]] {
        let out = b.andro_env(PHONE, args);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {}", text(&out));
        assert!(text(&out).contains("not an emulator"), "{}", text(&out));
        assert_eq!(b.calls(), Vec::<String>::new(), "{args:?}");
    }
    b.file("app.apk");
    let out = b.andro(&["-s", PHONE, "run", "app.apk", "--clean-after"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert_eq!(b.calls(), Vec::<String>::new(), "installed before refusing");

    let out = b.andro(&["stop"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(b.calls(), [format!("{EMU}|emu kill")]);
    let out = b.andro(&["status"]);
    assert_eq!(out.status.code(), Some(3), "{}", text(&out));
}

#[test]
fn stop_and_clean_do_not_choose_between_two_emulators() {
    let b = Sandbox::new("two-emulators");
    let other = "emulator-5556";
    let fleet = [(EMU, "device"), (other, "device")];
    b.fleet(&fleet);
    for args in [
        &["stop"][..],
        &["clean", "--yes"],
        &["status"],
        &["wait"],
        &["up"],
    ] {
        let out = b.andro(args);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {}", text(&out));
        for word in [EMU, other, "-s <serial>"] {
            assert!(text(&out).contains(word), "{args:?}: {}", text(&out));
        }
        assert_eq!(b.calls(), Vec::<String>::new(), "{args:?}");
    }
    let out = b.andro(&["-s", other, "stop"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(b.calls(), [format!("{other}|emu kill")]);

    // The one that is left may run on this home.
    b.fleet(&fleet);
    let out = b.andro(&["-s", other, "clean", "--yes"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(b.home().join("sdk").exists());
    let out = b.andro(&["-s", EMU, "clean", "--yes"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(!b.home().exists());
}

#[test]
fn a_named_emulator_must_still_fit_the_profile() {
    let b = Sandbox::new("profile");
    b.file("app.apk");
    b.fleet(&[(EMU, "device"), (PHONE, "device")]);
    let install = ["-s", EMU, "install", "app.apk"];
    fs::write(b.root.join("avd-name"), "andro-tv\nOK\n").unwrap();
    let out = b.andro(&install);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(!b.calls().iter().any(|c| c.contains("|install ")));
    // One andro did not create has no profile to fit.
    fs::write(b.root.join("avd-name"), "Pixel_9\nOK\n").unwrap();
    let out = b.andro(&install);
    assert!(out.status.success(), "{}", text(&out));
    assert!(b.calls().iter().any(|c| c.contains("|install ")));
}

/// It would reset andro's AVDs, whatever device was named.
#[test]
fn autoclean_takes_no_device() {
    let b = Sandbox::new("autoclean-serial");
    b.fleet(&[(PHONE, "device")]);
    b.avd("pixel");
    let data = b.home().join("avd/andro.avd/userdata-qemu.img.qcow2");
    let out = b.andro(&["-s", PHONE, "autoclean", "--reset", "--yes"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(data.exists());
    // The variable is there for other tools.
    let out = b.andro_env(PHONE, &["autoclean", "--reset", "--yes"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(!data.exists());
}

// ---- the right app on the right device -------------------------------------------

/// The emulator was still starting when it was asked for its name: `run` waited for
/// it and installed the phone app on the TV.
#[test]
fn an_emulator_that_was_still_starting_must_fit_the_profile() {
    let b = Sandbox::new("late-profile");
    b.file("app.apk");
    b.fleet(&[(EMU, "offline")]);
    b.provisioned("exit 0");
    b.avd("pixel");
    fs::write(b.root.join("avd-name"), "error: closed\n").unwrap();
    std::thread::scope(|s| {
        s.spawn(|| {
            std::thread::sleep(Duration::from_millis(500));
            fs::write(b.root.join("avd-name"), "andro-tv\nOK\n").unwrap();
            fs::write(b.root.join("booted"), "").unwrap();
        });
        // Not booted before that.
        let adb = b.home().join("sdk/platform-tools/adb");
        let script = fs::read_to_string(&adb).unwrap().replace(
            "sys.boot_completed') echo 1;;",
            "sys.boot_completed') [ ! -e booted ] || echo 1;;",
        );
        fs::write(&adb, script).unwrap();
        let out = b.andro(&["install", "app.apk"]);
        assert_eq!(out.status.code(), Some(1), "{}", text(&out));
        assert!(text(&out).contains("andro-tv"), "{}", text(&out));
    });
    assert!(!b.calls().iter().any(|c| c.contains("|install ")));
}

/// An update of a system app is not in the third-party list: another app was
/// reported as installed, and launched.
#[test]
fn an_update_of_a_system_app_is_not_taken_for_another_app() {
    let b = Sandbox::new("system-app");
    b.file("chrome.apk");
    b.provisioned("exit 0");
    b.avd("pixel");
    b.adb(&format!(
        "{ONLINE} {BOOTED} 'shell pm list packages -3') echo package:com.other;; \
         'shell pm list packages') echo package:com.other; echo package:com.android.chrome;; \
         'shell dumpsys package packages') printf 'Package [com.other] (1):\\n\
         lastUpdateTime=2026-01-01 00:00:00\\nPackage [com.android.chrome] (2):\\n\
         lastUpdateTime=2026-12-01 00:00:00\\nHidden system packages:\\n\
         Package [com.android.chrome] (3):\\nlastUpdateTime=2009-01-01 00:00:00\\n';; \
         *resolve-activity*com.other*) echo com.other/.Main;; \
         *resolve-activity*com.android.chrome*) echo com.android.chrome/.Main;;"
    ));
    let out = b.andro(&["run", "chrome.apk"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        text(&out).contains("com.android.chrome launched"),
        "{}",
        text(&out)
    );
}

/// A debug build with LeakCanary has two icons: Android then answers with its
/// "choose an app" screen instead of an activity of the package.
#[test]
fn an_app_with_two_launcher_icons_is_launched() {
    let b = Sandbox::new("two-icons");
    b.adb(&format!(
        "{ONLINE} {BOOTED} *resolve-activity*) \
         echo android/com.android.internal.app.ResolverActivity;; \
         *query-activities*category.LAUNCHER*) printf '2 activities found:\\n  Activity #0:\\n\
         \\x20   priority=0 match=0x108000\\n    com.x/.Main\\n  Activity #1:\\n    com.x/leak.Icon\\n';;"
    ).replace("\\x20", " "));
    b.provisioned("exit 0");
    b.avd("pixel");
    let out = b.andro(&["launch", "com.x"]);
    assert!(out.status.success(), "{}", text(&out));
    let calls = fs::read_to_string(b.root.join("adb-calls")).unwrap();
    assert!(calls.contains("am start -n 'com.x/.Main'"), "{calls}");

    // When Android refuses to start it, its reason is the one to give.
    b.adb(&format!(
        "{ONLINE} {BOOTED} *resolve-activity*) echo com.x/.Main;; \
         *'am start'*) echo 'Error: Activity not exported';;"
    ));
    let out = b.andro(&["launch", "com.x"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("not exported"), "{}", text(&out));
}

/// The `.apks` that bundletool builds holds the splits of every device: adb refuses
/// them all together, bundletool picks the right ones.
#[test]
fn a_bundletool_archive_is_reduced_to_the_splits_of_the_device() {
    let b = Sandbox::new("apks-set");
    b.fleet(&[(EMU, "device")]);
    b.file("home/bundletool.jar");
    b.tool(
        "jdk/Contents/Home/bin/java",
        r#"[ "$3" != extract-apks ] || for a; do case "$a" in --output-dir=*) : > "${a#*=}/matched.apk";; esac; done"#,
    );
    for f in ["toc.pb", "splits/base-xxhdpi.apk", "splits/base-hdpi.apk"] {
        b.file(&format!("set/{f}"));
    }
    let zip = |out: &str, files: &[&str]| {
        let made = Command::new("zip")
            .args(["-q", "-r", out])
            .args(files)
            .current_dir(b.root.join("set"))
            .status()
            .unwrap();
        assert!(made.success());
    };
    zip("../set.apks", &["toc.pb", "splits"]);
    zip("../plain.apks", &["splits"]);

    let installed = |target: &str| {
        let out = b.andro(&["-s", EMU, "install", target]);
        assert!(out.status.success(), "{}", text(&out));
        b.calls()
            .into_iter()
            .find(|c| c.contains("|install"))
            .unwrap()
    };
    let call = installed("set.apks");
    assert!(call.contains("matched.apk"), "{call}");
    assert!(!call.contains("hdpi"), "{call}");
    // Other tools make `.apks` too, with the splits of one device.
    let call = installed("plain.apks");
    assert!(
        call.contains("xxhdpi") && call.contains("base-hdpi"),
        "{call}"
    );
    let left: Vec<_> = fs::read_dir(b.home().join("tmp")).unwrap().collect();
    assert!(left.is_empty(), "{left:?}");
}

// ---- the user's environment --------------------------------------------------------

/// Ctrl-C on whatever a script runs next reached the emulator that it had booted.
#[test]
fn the_emulator_is_not_in_the_process_group_of_the_caller() {
    let b = Sandbox::new("group");
    b.adb(&format!("'emu avd name') exit 1;; {ONCE_STARTED} {BOOTED}"));
    b.provisioned("exit 0");
    b.avd("pixel");
    b.tool(
        "sdk/emulator/emulator",
        "echo $$ $(ps -o pgid= -p $$) > group; : > started",
    );
    let out = b.andro(&["up"]);
    assert!(out.status.success(), "{}", text(&out));
    let group = fs::read_to_string(b.root.join("group")).unwrap();
    let (pid, pgid) = group.trim().split_once(' ').unwrap();
    assert_eq!(pid, pgid);
}

/// These two lead adb to another server than andro's, whatever its port is: `clean`
/// would then stop that one.
#[test]
fn another_adb_server_named_in_the_environment_is_not_used() {
    let b = Sandbox::new("adb-env");
    b.adb(
        "devices) echo 'List of devices attached'; \
         echo \"[$ADB_SERVER_SOCKET$ANDROID_ADB_SERVER_ADDRESS]\" > server;;",
    );
    let out = Command::new(BIN)
        .arg("--home")
        .arg(b.home())
        .arg("status")
        .env("ADB_SERVER_SOCKET", "tcp:5037")
        .env("ANDROID_ADB_SERVER_ADDRESS", "10.0.0.1")
        .env_remove("ANDROID_SERIAL")
        .current_dir(&b.root)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3), "{}", text(&out));
    assert_eq!(
        fs::read_to_string(b.root.join("server")).unwrap().trim(),
        "[]"
    );
}

/// `andro list | head -1` ended with a panic, an abort in the released binary.
#[test]
fn a_reader_that_leaves_early_is_not_a_crash() {
    let b = Sandbox::new("pipe");
    b.adb(
        "devices) printf 'List of devices attached\\nemulator-5554\\tdevice\\n';; \
         'shell pm list packages'*|'logcat -d') i=0; while [ $i -lt 9000 ]; do \
         echo package:com.example.number$i; i=$((i+1)); done;;",
    );
    for args in [
        "list",
        "list --json",
        "logcat --dump",
        "completions zsh",
        "doctor",
    ] {
        let out = Command::new("/bin/sh")
            .arg("-c")
            .arg(format!(
                "{{ '{BIN}' --home home {args}; echo \"code $?\" >&2; }} | true"
            ))
            .env("HOME", b.root.join("user"))
            .env_remove("ANDROID_SERIAL")
            .current_dir(&b.root)
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(err.trim(), "code 0", "{args}");
    }
}

// ---- the andro home and its settings -----------------------------------------------

/// With a relative `--home`, or one behind a link, the path in an AVD's config did
/// not look like one of andro's images: the image in use was pruned.
#[test]
fn an_image_in_use_is_kept_however_the_home_is_written() {
    let b = Sandbox::new("images-relative");
    b.adb(NONE_ATTACHED);
    let img = b.file(&format!("home/sdk/{}/system.img", image()));
    b.avd("pixel");
    let absolute = b.home().join("sdk").join(image());
    fs::write(
        b.home().join("avd/andro.avd/config.ini"),
        format!("image.sysdir.1={}/\n", absolute.display()),
    )
    .unwrap();
    symlink(b.home(), b.root.join("link")).unwrap();
    for home in ["home", "./home/", "link"] {
        let out = Command::new(BIN)
            .args(["--home", home, "autoclean", "--images", "--yes"])
            .env("HOME", b.root.join("user"))
            .current_dir(&b.root)
            .output()
            .unwrap();
        assert!(out.status.success(), "{home}: {}", text(&out));
        assert!(img.exists(), "{home}: in use");
    }
}

/// The tools write the home in their files and run from other directories.
#[test]
fn a_relative_home_is_made_absolute() {
    let b = Sandbox::new("relative");
    let out = Command::new(BIN)
        .args(["--home", "home", "doctor"])
        .env("HOME", b.root.join("user"))
        .current_dir(&b.root)
        .output()
        .unwrap();
    let shown = text(&out);
    let home = shown.lines().find_map(|l| l.strip_prefix("home:")).unwrap();
    assert!(Path::new(home.trim()).is_absolute(), "{shown}");
}

/// Like an `ANDRO_API` that is not a number: the default took its place, and `up`
/// replaced the AVD that was meant.
#[test]
fn a_setting_that_cannot_be_read_is_refused() {
    let b = Sandbox::new("settings");
    let config = b.home().join("config.toml");
    for (line, word) in [
        ("api = android-34", "android-34"),
        ("playstore = ture", "ture"),
        ("snapshot = 2", "snapshot"),
        ("cores = many", "many"),
        ("memory = 4GB", "4GB"),
    ] {
        fs::write(&config, format!("# mine\n{line}\n")).unwrap();
        let out = b.andro(&["doctor"]);
        assert_eq!(out.status.code(), Some(1), "{line}: {}", text(&out));
        for w in [word, "config.toml"] {
            assert!(text(&out).contains(w), "{line}: {}", text(&out));
        }
    }
    // Nothing after the `=` is no choice, as for the variable.
    fs::write(&config, "api =\ndevice = \"\"\n").unwrap();
    let out = b.andro(&["doctor"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("android-36;"), "{}", text(&out));
    assert!(text(&out).contains("device: pixel"), "{}", text(&out));
    // Text in another encoding is not an absent file.
    fs::write(&config, b"device = \"\xff\"\napi = 34\n").unwrap();
    let out = b.andro(&["doctor"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
}

/// `playstore = true` in the file is about phones: it made `--tv` impossible.
#[test]
fn a_play_store_default_does_not_forbid_the_tv() {
    let b = Sandbox::new("playstore-tv");
    fs::write(b.home().join("config.toml"), "playstore = true\n").unwrap();
    let out = b.andro(&["--tv", "doctor"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains(";android-tv;"), "{}", text(&out));
    let out = b.andro(&["doctor"]);
    assert!(text(&out).contains("google_apis_playstore"));
}

#[test]
fn pull_does_not_bring_a_removed_home_back() {
    let b = Sandbox::new("pull-gone");
    fs::remove_dir_all(b.home()).unwrap();
    let out = b.andro(&["pull", "/sdcard/x"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(!b.home().exists());
}

/// Cut before its `.ini` was written, the first AVD stayed in the way of the next
/// ones. One that was used is kept: it holds data.
#[test]
fn a_first_avd_cut_half_way_is_made_again() {
    let b = Sandbox::new("avd-cut");
    b.adb(&format!("'emu avd name') exit 1;; {ONCE_STARTED} {BOOTED}"));
    b.provisioned(AVDMANAGER);
    b.file("home/avd/andro.avd/userdata.img");
    let out = b.andro(&["up"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(b.home().join("avd/andro.avd/config.ini").exists());

    let _ = fs::remove_file(b.root.join("started"));
    fs::remove_file(b.home().join("avd/andro.ini")).unwrap();
    let data = b.file("home/avd/andro.avd/userdata-qemu.img.qcow2");
    let out = b.andro(&["up"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(data.exists());
}
