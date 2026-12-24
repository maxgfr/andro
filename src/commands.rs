//! Command orchestration for the native emulator. Heavy lifting lives in
//! `provision`/`sdk`/`emulator`; these functions sequence the steps.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::config::Config;
use crate::emulator;
use crate::emulator::InstallInput;
use crate::provision::{self, EmulatorState};
use crate::sdk::{Profile, Sdk};

fn sdk(cfg: &Config) -> Sdk {
    Sdk::new(cfg.home.clone())
}

/// The SDK aimed at the device to act on, chosen before anything is done.
fn device(cfg: &Config) -> Result<Sdk> {
    provision::on_device(&sdk(cfg), cfg)
}

/// The same for a command that deletes what a device holds: with none attached yet,
/// adb would run it on the first one to come.
fn device_to_change(cfg: &Config) -> Result<Sdk> {
    let s = device(cfg)?;
    // When nothing can be listed, the command gets adb's own error.
    if s.serial().is_none() && provision::devices(&s).is_ok() {
        bail!("no device is attached — nothing was changed");
    }
    Ok(s)
}

/// The same for the commands about the emulator itself.
fn emulator_device(cfg: &Config) -> Result<Sdk> {
    provision::on_emulator(&sdk(cfg), cfg)
}

/// `andro up` — provision and boot, or wait for the device named with `-s`.
pub fn up(cfg: &Config) -> Result<()> {
    provision::up(&sdk(cfg), cfg)?;
    match &cfg.serial {
        Some(serial) => println!("✅ {serial} ready"),
        None => println!(
            "✅ emulator ready ({:?}, android-{}, {})",
            cfg.profile, cfg.api, cfg.device
        ),
    }
    Ok(())
}

/// `andro run <target>` — provision/boot, install, launch. `target` is a single
/// `.apk`, a directory of split apks, a `.xapk`/`.apks`/`.apkm` bundle, or an `.aab`
/// (converted to device-matched splits with bundletool).
pub fn run(
    cfg: &Config,
    target: &Path,
    launch: bool,
    clean_after: bool,
    downgrade: bool,
) -> Result<()> {
    if !target.exists() {
        bail!("install target not found: {}", target.display());
    }
    if clean_after {
        // `clean` stops an emulator: refuse any other device before installing on it.
        emulator_device(cfg)?;
    }
    let s = provision::up(&sdk(cfg), cfg)?;

    let pkgs = ["shell", "pm", "list", "packages", "-3"];
    // Without this list nothing tells the new package from those already there.
    let before = s
        .adb_capture(&pkgs)
        .ok()
        .map(|o| emulator::parse_packages(&o));
    let name = target.file_name().and_then(|n| n.to_str()).unwrap_or("app");
    eprintln!("📦 installing {name}…");
    install_target(&s, target, downgrade)?;
    let after = emulator::parse_packages(&s.adb_capture(&pkgs)?);

    let pkg = before
        .and_then(|b| emulator::newly_installed(&b, &after).into_iter().next())
        // Reinstalling an app the device already has adds nothing to the package
        // list, so fall back to whichever third-party package was just written,
        // never to an arbitrary one.
        .or_else(|| just_updated_package(&s, &after));
    println!("✅ installed {}", pkg.as_deref().unwrap_or(name));

    if launch {
        let pkg = pkg.context(
            "installed, but could not tell which package it is — \
             start it with `andro launch <pkg>` (`andro list` shows the names)",
        )?;
        eprintln!("🚀 launching {pkg} ({:?})…", cfg.profile);
        launch_app(&s, cfg, &pkg)?;
        println!("✅ {pkg} launched");
    }
    if clean_after {
        clean(cfg, true)?;
    }
    Ok(())
}

/// The third-party package with the freshest `lastUpdateTime`, i.e. the one the
/// install just refreshed. Best-effort: `None` if dumpsys can't be read.
fn just_updated_package(s: &Sdk, candidates: &[String]) -> Option<String> {
    let out = s.adb_try(&["shell", "dumpsys", "package", "packages"])?;
    emulator::most_recently_updated(&out, candidates)
}

/// Install whatever `target` is — single apk, split-apk directory, bundle zip, or
/// `.aab` (converted to device-matched splits with bundletool first).
fn install_target(s: &Sdk, target: &Path, downgrade: bool) -> Result<()> {
    match emulator::classify_install_input(target, target.is_dir()) {
        InstallInput::Single => install_apks(s, &[target.to_path_buf()], downgrade),
        InstallInput::MultiApk => install_apks(s, &collect_apks(target)?, downgrade),
        // Unzip the bundle into scratch space, then install whatever apks it holds.
        InstallInput::Bundle => install_into_tmp(s, downgrade, |tmp| extract_zip(target, tmp)),
        // adb can't install an .aab — bundletool turns it into the splits matching
        // the booted emulator (talking to it over andro's private adb port), which
        // we then install-multiple with andro's usual flags.
        InstallInput::Aab => {
            provision::ensure_bundletool(s)?;
            install_into_tmp(s, downgrade, |tmp| build_aab_splits(s, target, tmp))
        }
    }
}

/// Populate a pid-scoped scratch dir under `~/.andro/tmp` with loose `.apk`s via
/// `produce`, install them, then sweep the dir. Pid-scoping keeps concurrent runs
/// from colliding; `autoclean`/`clean` reclaim anything left behind on a crash.
fn install_into_tmp(
    s: &Sdk,
    downgrade: bool,
    produce: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    let tmp = s.tmp_dir().join(format!("extract-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).with_context(|| format!("create {}", tmp.display()))?;
    let res = (|| {
        produce(&tmp)?;
        install_apks(s, &collect_apks(&tmp)?, downgrade)
    })();
    let _ = fs::remove_dir_all(&tmp);
    res
}

/// Convert an `.aab` into the splits matching the booted emulator, leaving loose
/// `.apk`s in `dest`. Three bundletool steps, all reusing one device spec so build
/// and extract agree: read the emulator's spec (abi/density/sdk/locale), build only
/// the APKs that device needs, then `extract-apks` (which reads the set's `toc.pb`)
/// emits exactly the matched splits — no mutually-exclusive standalones. The spec and
/// intermediate archive live outside `dest` so `collect_apks` only sees the apks.
fn build_aab_splits(s: &Sdk, aab: &Path, dest: &Path) -> Result<()> {
    let pid = std::process::id();
    let spec = s.tmp_dir().join(format!("aab-spec-{pid}.json"));
    let apks = s.tmp_dir().join(format!("aab-{pid}.apks"));
    let _ = fs::remove_file(&spec);
    let _ = fs::remove_file(&apks);
    let res = (|| {
        s.bundletool(&[
            "get-device-spec",
            "--connected-device",
            &format!("--adb={}", s.adb().display()),
            &format!("--output={}", spec.display()),
            "--overwrite",
        ])
        .context("bundletool get-device-spec failed (is the emulator booted?)")?;
        s.bundletool(&[
            "build-apks",
            &format!("--bundle={}", aab.display()),
            &format!("--output={}", apks.display()),
            &format!("--device-spec={}", spec.display()),
            "--overwrite",
        ])
        .context("bundletool build-apks failed")?;
        s.bundletool(&[
            "extract-apks",
            &format!("--apks={}", apks.display()),
            &format!("--device-spec={}", spec.display()),
            &format!("--output-dir={}", dest.display()),
        ])
        .context("bundletool extract-apks failed")?;
        Ok(())
    })();
    let _ = fs::remove_file(&spec);
    let _ = fs::remove_file(&apks);
    res
}

/// Install one or many apks via `adb install` / `install-multiple`, granting
/// runtime permissions (`-g`) and allowing test packages (`-t`).
fn install_apks(s: &Sdk, apks: &[PathBuf], downgrade: bool) -> Result<()> {
    if apks.is_empty() {
        bail!("no .apk files to install");
    }
    let verb = if apks.len() == 1 {
        "install"
    } else {
        "install-multiple"
    };
    let mut args: Vec<String> = vec![verb.into(), "-r".into(), "-g".into(), "-t".into()];
    if downgrade {
        args.push("-d".into());
    }
    for a in apks {
        args.push(a.to_string_lossy().into_owned());
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = s
        .adb_capture(&refs)
        .with_context(|| format!("adb {verb} failed"))?;
    reject_failure(&out).with_context(|| format!("adb {verb} failed"))
}

/// adb can exit 0 on an install or uninstall the device refused, and only say
/// `Failure [REASON]`.
fn reject_failure(out: &str) -> Result<()> {
    match out.lines().find(|l| l.trim_start().starts_with("Failure")) {
        Some(line) => bail!("{}", line.trim()),
        None => Ok(()),
    }
}

/// All `.apk` files under `dir` (recursively), sorted for a deterministic set.
fn collect_apks(dir: &Path) -> Result<Vec<PathBuf>> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
        for entry in fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
            let p = entry?.path();
            if p.is_dir() {
                walk(&p, out)?;
            } else if p
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("apk"))
            {
                out.push(p);
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(dir, &mut out)?;
    out.sort();
    if out.is_empty() {
        bail!("no .apk files found in {}", dir.display());
    }
    Ok(out)
}

/// Extract a zip (`.xapk`/`.apks`/`.apkm`) with the system `unzip`.
fn extract_zip(archive: &Path, dest: &Path) -> Result<()> {
    let status = Command::new("unzip")
        .arg("-q")
        .arg("-o")
        .arg(archive)
        .arg("-d")
        .arg(dest)
        .status()
        .context("failed to spawn unzip")?;
    if !status.success() {
        bail!("unzip failed for {}", archive.display());
    }
    Ok(())
}

/// `andro launch <pkg>` — launch an already-installed app (boots if needed).
pub fn launch(cfg: &Config, pkg: &str) -> Result<()> {
    let s = provision::up(&sdk(cfg), cfg)?;
    eprintln!("🚀 launching {pkg} ({:?})…", cfg.profile);
    launch_app(&s, cfg, pkg)?;
    println!("✅ {pkg} launched");
    Ok(())
}

/// `andro uninstall <pkg>` — remove an installed app.
pub fn uninstall(cfg: &Config, pkg: &str) -> Result<()> {
    let s = device_to_change(cfg)?;
    s.adb_capture(&["uninstall", pkg])
        .and_then(|out| reject_failure(&out))
        .with_context(|| format!("failed to uninstall {pkg}"))?;
    println!("🗑  uninstalled {pkg}");
    Ok(())
}

/// `andro shell [args…]` — passthrough to `adb shell`.
pub fn shell(cfg: &Config, args: &[String]) -> Result<()> {
    let s = device(cfg)?;
    let status = s
        .command(&s.adb())
        .arg("shell")
        .args(args)
        .status()
        .context("failed to run adb shell")?;
    if !status.success() {
        bail!("adb shell exited with an error");
    }
    Ok(())
}

/// `andro screenshot [out.png]` — capture the screen to a PNG (defaults to CWD).
pub fn screenshot(cfg: &Config, out: Option<&Path>) -> Result<()> {
    let s = device(cfg)?;
    let dest = out
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("screenshot.png"));
    // exec-out keeps stdout binary-clean (raw screencap -p has no tty translation).
    let png = s
        .adb_bytes(&["exec-out", "screencap", "-p"])
        .context("screencap failed (is the emulator running?)")?;
    if !emulator::is_png(&png) {
        bail!(
            "screencap returned no complete image ({} bytes) — {} was not written",
            png.len(),
            dest.display()
        );
    }
    save(&dest, |to| Ok(fs::write(to, &png)?))?;
    println!("📸 saved {}", dest.display());
    Ok(())
}

/// Let `write` make a side file and move it over `dest` once it is whole, so a
/// failed capture leaves the previous one alone. A device or a pipe such as
/// `/dev/stdout` can only be written in place.
fn save(dest: &Path, write: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let failed = || format!("failed to write {}", dest.display());
    if dest.starts_with("/dev") || (dest.exists() && !dest.is_file()) {
        return write(dest).with_context(failed);
    }
    let target = fs::canonicalize(dest).unwrap_or_else(|_| dest.to_path_buf());
    let mut part = target.as_os_str().to_owned();
    part.push(format!(".{}.part", std::process::id()));
    let part = PathBuf::from(part);
    let res = write(&part).and_then(|()| Ok(fs::rename(&part, &target)?));
    if res.is_err() {
        let _ = fs::remove_file(&part);
    }
    res.with_context(failed)
}

/// `andro clear <pkg>` — wipe an app's data (`pm clear`); a fast pristine first-run.
pub fn clear(cfg: &Config, pkg: &str) -> Result<()> {
    let s = device_to_change(cfg)?;
    let out = s
        .adb_capture(&["shell", "pm", "clear", &emulator::sh_single_quote(pkg)])
        .with_context(|| format!("failed to clear {pkg}"))?;
    if !out.contains("Success") {
        bail!("pm clear failed for {pkg}: {out}");
    }
    println!("🧹 cleared data for {pkg}");
    Ok(())
}

/// `andro list` — installed packages (third-party by default; `--system` for all).
pub fn list(cfg: &Config, system: bool, json: bool) -> Result<()> {
    let s = device(cfg)?;
    let mut args = vec!["shell", "pm", "list", "packages"];
    if !system {
        args.push("-3");
    }
    let out = s.adb_capture(&args).context("failed to list packages")?;
    let mut pkgs = emulator::parse_packages(&out);
    pkgs.sort();
    if json {
        let body = pkgs
            .iter()
            .map(|p| format!("\"{p}\""))
            .collect::<Vec<_>>()
            .join(",");
        println!("[{body}]");
    } else {
        for p in pkgs {
            println!("{p}");
        }
    }
    Ok(())
}

/// `andro open <url>` — fire a VIEW intent (deep-link / URL-scheme testing).
pub fn open(cfg: &Config, url: &str, pkg: Option<&str>) -> Result<()> {
    let s = device(cfg)?;
    // Build the device-side command with the URL quoted, so a deep link with a
    // space, `&`, `?` or other shell metacharacter is not split by adb's
    // space-joining or the device shell (see `view_intent_command`).
    let command = emulator::view_intent_command(url, pkg);
    // am start's exit code is unreliable; inspect the output for an Error: line.
    let (ok, out) = s.adb_output(&["shell", &command]);
    if !ok || out.contains("Error:") {
        bail!("could not open {url}:\n{}", out.trim());
    }
    println!("🔗 opened {url}");
    Ok(())
}

/// `andro applog <pkg>` — stream just this app's logcat lines (filtered by PID).
pub fn applog(cfg: &Config, pkg: &str, clear: bool, crash: bool) -> Result<()> {
    let s = device(cfg)?;
    let pid = s
        .adb_capture(&["shell", "pidof", &emulator::sh_single_quote(pkg)])
        .unwrap_or_default()
        .split_whitespace()
        .next()
        .map(str::to_string)
        .unwrap_or_default();
    if pid.is_empty() {
        bail!("{pkg} is not running — launch it first (e.g. `andro launch {pkg}`)");
    }
    if clear {
        clear_log(&s);
    }
    let pid_arg = format!("--pid={pid}");
    let mut args = vec!["logcat", &pid_arg];
    if crash {
        args.push("AndroidRuntime:E");
        args.push("*:S");
    }
    let status = s
        .command(&s.adb())
        .args(&args)
        .status()
        .context("failed to run adb logcat")?;
    if !status.success() {
        bail!("adb logcat exited with an error");
    }
    Ok(())
}

/// Empty the log buffer. Android refuses now and then; say so, since the lines
/// that follow then include old ones.
fn clear_log(s: &Sdk) {
    if let Err(e) = s.adb_capture(&["logcat", "-c"]) {
        eprintln!("⚠️  the log buffer was not cleared: {e:#}");
    }
}

/// `andro wait` — block until the running emulator is ready (scriptable barrier).
pub fn wait(cfg: &Config, timeout_secs: u64, boot_only: bool) -> Result<()> {
    // The device may not be attached yet, named or not: this waits for it.
    let s = match cfg.serial.as_deref() {
        Some(serial) if !serial.is_empty() && sdk(cfg).adb().exists() => sdk(cfg).aimed_at(serial),
        Some(_) => device(cfg)?,
        None => sdk(cfg),
    };
    provision::wait_ready(&s, Duration::from_secs(timeout_secs), boot_only)?;
    println!("✅ ready");
    Ok(())
}

/// `andro push <local> <remote>` — copy a file onto the device.
pub fn push(cfg: &Config, local: &Path, remote: &str) -> Result<()> {
    let s = device(cfg)?;
    let l = local.to_string_lossy();
    s.adb_capture(&["push", l.as_ref(), remote])
        .with_context(|| format!("failed to push {}", local.display()))?;
    println!("⬆️  pushed {} → {remote}", local.display());
    Ok(())
}

/// `andro pull <remote> [local]` — copy a file off the device. Without `local`
/// it lands in the consolidated `~/.andro/tmp`.
pub fn pull(cfg: &Config, remote: &str, local: Option<&Path>) -> Result<()> {
    let s = device(cfg)?;
    let _ = fs::create_dir_all(s.tmp_dir());
    let dest = local.map(Path::to_path_buf).unwrap_or_else(|| {
        let name = Path::new(remote).file_name().unwrap_or_default();
        s.tmp_dir().join(name)
    });
    let d = dest.to_string_lossy();
    s.adb_capture(&["pull", remote, d.as_ref()])
        .with_context(|| format!("failed to pull {remote}"))?;
    println!("⬇️  pulled {remote} → {}", dest.display());
    Ok(())
}

/// `andro reverse <host_port> [device_port]` — bridge the Mac's port into the
/// emulator's localhost (so the device can reach a Metro/API server on the host).
pub fn reverse(
    cfg: &Config,
    host_port: Option<u16>,
    device_port: Option<u16>,
    list: bool,
    remove_all: bool,
) -> Result<()> {
    let s = device(cfg)?;
    if list {
        let out = s
            .adb_capture(&["reverse", "--list"])
            .context("adb reverse --list failed")?;
        println!("{out}");
        return Ok(());
    }
    if remove_all {
        s.adb_capture(&["reverse", "--remove-all"])
            .context("adb reverse --remove-all failed")?;
        println!("removed all reverse port bridges");
        return Ok(());
    }
    let hp = host_port.context("usage: andro reverse <host_port> [device_port]")?;
    let dp = device_port.unwrap_or(hp);
    s.adb_capture(&["reverse", &format!("tcp:{dp}"), &format!("tcp:{hp}")])
        .context("adb reverse failed")?;
    println!("🔁 device localhost:{dp} → host localhost:{hp}");
    Ok(())
}

/// `andro record [out.mp4]` — record the screen for `--time` seconds, then pull it.
/// (screenrecord hard-caps clips at 180s; no SIGINT plumbing needed.)
pub fn record(cfg: &Config, out: Option<&Path>, time_secs: u32) -> Result<()> {
    let s = device(cfg)?;
    let secs = time_secs.clamp(1, 180);
    let device_path = "/sdcard/andro-record.mp4";
    let dest = out
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("recording.mp4"));
    // A clip left by an earlier run must not pass for this one.
    let _ = s.adb_try(&["shell", "rm", "-f", device_path]);
    eprintln!("⏺  recording {secs}s…");
    s.adb_capture(&[
        "shell",
        "screenrecord",
        "--time-limit",
        &secs.to_string(),
        device_path,
    ])
    .context("screenrecord failed")?;
    save(&dest, |to| {
        s.adb_capture(&["pull", device_path, to.to_string_lossy().as_ref()])
            .context("failed to pull recording")?;
        let clip = fs::metadata(to)?;
        if clip.is_file() && clip.len() == 0 {
            bail!("the recording is empty");
        }
        Ok(())
    })?;
    let _ = s.adb_try(&["shell", "rm", device_path]);
    println!("🎬 saved {}", dest.display());
    Ok(())
}

/// `andro test <pkg>` — run instrumentation tests, exit non-zero on failure.
/// Assumes the app + test APKs are installed (e.g. via `run` on a split set).
pub fn test(cfg: &Config, pkg: &str, runner: Option<&str>, class: Option<&str>) -> Result<()> {
    let s = device(cfg)?;
    let runner = runner.unwrap_or("androidx.test.runner.AndroidJUnitRunner");
    // Quoted for the device shell: it would expand `$Inner` in `Outer$Inner`.
    let target = emulator::sh_single_quote(&format!("{pkg}/{runner}"));
    let class = class.map(emulator::sh_single_quote);
    let mut args = vec!["shell", "am", "instrument", "-w"];
    if let Some(c) = &class {
        args.push("-e");
        args.push("class");
        args.push(c);
    }
    args.push(&target);
    let (ok, out) = s.adb_output(&args);
    print!("{out}");
    if !ok {
        bail!("instrumentation tests failed: adb exited with an error");
    }
    if let Err(why) = emulator::instrumentation_verdict(&out) {
        bail!("instrumentation tests failed: {why}");
    }
    println!("✅ tests passed");
    Ok(())
}

/// Launch the app by resolving its launchable activity for the profile's
/// category (falling back to the other category), then `am start`. This avoids
/// `monkey`, whose exit code is unreliable.
fn launch_app(s: &Sdk, cfg: &Config, pkg: &str) -> Result<()> {
    let categories = match cfg.profile {
        Profile::Tv => [Profile::Tv, Profile::Phone],
        Profile::Phone => [Profile::Phone, Profile::Tv],
    };
    for profile in categories {
        let cat = profile.launch_category();
        let (_, resolved) = s.adb_output(&[
            "shell",
            "cmd",
            "package",
            "resolve-activity",
            "--brief",
            "-c",
            cat,
            &emulator::sh_single_quote(pkg),
        ]);
        if let Some(component) = emulator::parse_resolved_activity(&resolved, pkg) {
            // Quoted: an activity can be a nested class (`.Main$Tv`).
            let component = emulator::sh_single_quote(&component);
            let (ok, out) = s.adb_output(&["shell", "am", "start", "-n", &component]);
            if ok && !out.contains("Error:") {
                return Ok(());
            }
        }
    }
    bail!("could not find a launchable activity for {pkg}");
}

/// `andro status` — exits 0 (booted) / 2 (running, not booted) / 3 (not running)
/// so scripts can branch; `--json` prints a flat object. Exits 1 when adb does
/// not answer: that is not "not running".
pub fn status(cfg: &Config, json: bool) -> Result<()> {
    let s = emulator_device(cfg)?;
    let state = provision::emulator_state(&s);
    if let EmulatorState::Unknown(why) = &state {
        bail!("could not tell whether the emulator is running ({why})")
    }
    let running = state != EmulatorState::Stopped;
    // Only an attached one is asked: a phone would answer in its place.
    let booted = state == EmulatorState::Online && provision::is_booted(&s);
    // Which AVD is actually up — not necessarily the one this profile asks for.
    let running_avd = if running {
        provision::running_avd_name(&s)
    } else {
        None
    };
    if json {
        let running_avd_json = running_avd
            .as_deref()
            .map(|n| format!("\"{n}\""))
            .unwrap_or_else(|| "null".to_string());
        println!(
            "{{\"running\":{running},\"booted\":{booted},\"avd\":\"{}\",\"running_avd\":{running_avd_json},\"profile\":\"{:?}\",\"api\":{},\"adb_port\":{}}}",
            cfg.profile.avd_name(),
            cfg.profile,
            cfg.api,
            crate::sdk::ADB_SERVER_PORT
        );
    } else if running {
        match running_avd.as_deref() {
            Some(avd) => println!("emulator: running (avd={avd}, booted={booted})"),
            None => println!("emulator: running (booted={booted})"),
        }
    } else {
        println!("emulator: not running");
    }
    // process::exit skips stdout's buffer flush — do it explicitly.
    let _ = std::io::stdout().flush();
    std::process::exit(if booted {
        0
    } else if running {
        2
    } else {
        3
    });
}

/// `andro stop` — stop the emulator, keep `~/.andro`.
///
/// `adb emu kill` is fire-and-forget and does not always take: a kill sent while
/// the emulator is still early in its boot is acknowledged and ignored, and the
/// old code announced "emulator stopped" either way, leaving a live emulator
/// behind an exit code of 0. Confirm the device really goes away, ask a second
/// time if it hasn't, and fail loudly rather than lie.
pub fn stop(cfg: &Config) -> Result<()> {
    let s = emulator_device(cfg)?;
    if stop_emulator(&s)? {
        println!("⏹  emulator stopped");
    } else {
        println!("emulator not running");
    }
    Ok(())
}

/// How long a single `emu kill` gets to actually detach the device.
const STOP_TIMEOUT: Duration = Duration::from_secs(20);

/// Stop the emulator and wait until it is really gone, asking a second time if
/// the first request was ignored. False when none was running. Errors when it is
/// still there after that, or when adb cannot tell.
fn stop_emulator(s: &Sdk) -> Result<bool> {
    match provision::emulator_state(s) {
        EmulatorState::Stopped => return Ok(false),
        EmulatorState::Unknown(why) => {
            bail!("could not tell whether the emulator is running ({why})")
        }
        EmulatorState::Online | EmulatorState::Unreachable(_) => {}
    }
    for attempt in 0..2 {
        let _ = s.adb_try(&["emu", "kill"]);
        if wait_until_gone(s, STOP_TIMEOUT)? {
            return Ok(true);
        }
        if attempt == 0 {
            eprintln!("… emulator still attached, asking again");
        }
    }
    bail!("emulator did not stop — run `andro status`, then try again");
}

/// Poll until the emulator is known to be gone. True if it went away in time. An
/// adb that stops answering proves nothing: after a few tries, that is an error.
fn wait_until_gone(s: &Sdk, timeout: Duration) -> Result<bool> {
    const SILENT_POLLS: u32 = 3;
    let start = std::time::Instant::now();
    let mut silent = 0;
    loop {
        match provision::emulator_state(s) {
            EmulatorState::Stopped => return Ok(true),
            EmulatorState::Unknown(why) => {
                silent += 1;
                if silent == SILENT_POLLS {
                    bail!("could not confirm that the emulator stopped ({why})");
                }
            }
            EmulatorState::Online | EmulatorState::Unreachable(_) => silent = 0,
        }
        if start.elapsed() > timeout {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// `andro clean` — kill the emulator and remove `~/.andro`.
pub fn clean(cfg: &Config, yes: bool) -> Result<()> {
    // Check existence BEFORE any adb call, and keep `Sdk::command` from creating
    // its contained dirs under a missing home (see `Sdk::command`) — together
    // that is what makes "nothing left behind" hold for later commands too.
    if !cfg.home.exists() {
        println!("nothing to clean ({} does not exist)", cfg.home.display());
        return Ok(());
    }
    if !yes {
        println!(
            "This will permanently remove {}.\nRe-run with --yes to confirm.",
            cfg.home.display()
        );
        return Ok(());
    }
    let s = sdk(cfg);
    // Removing a link would leave everything behind it and still say "removed".
    // Rebuilt from its parts: a trailing slash makes the system follow the link.
    if s.home().components().collect::<PathBuf>().is_symlink() {
        bail!(
            "{} is a symlink, and andro deletes nothing through one — remove {} yourself",
            cfg.home.display(),
            fs::canonicalize(&cfg.home).map_or_else(|_| "it".into(), |p| p.display().to_string())
        );
    }
    require_andro_home(&s)?;
    // These target andro's dedicated adb port, not the user's global 5037 server.
    // Confirm the emulator is really gone before deleting the tree: unlinking it
    // under a live emulator leaves a process running with no adb left to kill it.
    // Any other one may run on this tree too, so none may be left.
    emulator_device(cfg)
        .and_then(|e| stop_emulator(&e))
        .and_then(|_| provision::require_stopped(&s))
        .with_context(|| {
            format!(
                "nothing was removed — once no emulator runs, you can also delete {} yourself",
                cfg.home.display()
            )
        })?;
    let _ = s.adb_try(&["kill-server"]);
    // The JDK tells that the home is andro's: it stays until these are gone, so
    // that a `clean` cut short can be run again.
    for first in [s.sdk_root(), s.avd_home()] {
        provision::remove_entry(&first)?;
    }
    fs::remove_dir_all(&cfg.home)
        .with_context(|| format!("failed to remove {}", cfg.home.display()))?;
    println!("🗑  removed {} — nothing left behind", cfg.home.display());
    Ok(())
}

/// Refuse a `--home` that andro never set up: `clean` would delete all of it, and
/// `autoclean` its `tmp`, which may well be someone else's.
fn require_andro_home(s: &Sdk) -> Result<()> {
    // The JDK comes first, so every home that got further has one. An SDK or AVDs
    // without it are another program's: `~/Library/Android` holds Android Studio's.
    if s.home().join("jdk").is_dir() {
        return Ok(());
    }
    let mut theirs = foreign_entries(s)?;
    theirs.retain(|n| n != "config.toml");
    for d in ["sdk", "avd"] {
        if s.home().join(d).exists() {
            theirs.push(d.into());
        }
    }
    if theirs.is_empty() {
        return Ok(());
    }
    bail!(
        "{} does not look like an andro home (it holds {}, and no JDK of andro's) — \
         nothing was removed",
        s.home().display(),
        theirs.join(", ")
    )
}

/// Options for `andro autoclean`.
#[derive(Debug, Default, Clone, Copy)]
pub struct AutocleanOpts {
    pub dry_run: bool,
    pub reset: bool,
    pub images: bool,
    pub deep: bool,
    pub legacy: bool,
    pub yes: bool,
}

/// `andro autoclean` — reclaim temp/cache/log/stale-locks (safe), and behind
/// `--yes`, factory-reset the AVD (`--reset`) and prune unused images (`--images`).
/// Never wipes the SDK/JDK/active image (that's `clean`), never touches user files.
pub fn autoclean(cfg: &Config, opts: &AutocleanOpts) -> Result<()> {
    if !cfg.home.exists() {
        println!("nothing to clean ({} does not exist)", cfg.home.display());
        return Ok(());
    }
    let s = sdk(cfg);
    require_andro_home(&s)?;
    // Asking adb starts its server, which writes its key and its log. A preview
    // writes nothing, so it only looks for a process that holds an AVD.
    if opts.dry_run {
        if let Some(pid) = provision::avd_holder(&s) {
            bail!("emulator is running (process {pid}) — run `andro stop` first");
        }
    } else {
        provision::require_stopped(&s)
            .context("nothing was removed — run `andro stop` first, then `andro autoclean`")?;
    }
    let reset = opts.reset || opts.deep;
    let images = opts.images || opts.deep;
    let dry = opts.dry_run;
    let mut sweep = Sweep {
        dry,
        failed: Vec::new(),
    };
    let mut freed: u64 = 0;

    println!("SAFE (regenerates, no re-download):");
    freed += sweep.reclaim(&s, &s.tmp_dir(), "tmp/");
    freed += sweep.reclaim(&s, &s.home().join(".extract"), ".extract (legacy)");
    freed += sweep.reclaim(&s, &s.android_home().join("cache"), ".android/cache");
    for f in [
        "emu-update-last-check.ini",
        "emu-last-feature-flags.protobuf",
        "userid",
    ] {
        freed += sweep.reclaim(&s, &s.android_home().join(f), &format!(".android/{f}"));
    }
    if let Ok(rd) = fs::read_dir(s.android_home()) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with("modem-nv-ram") {
                freed += sweep.reclaim(&s, &e.path(), &format!(".android/{name}"));
            }
        }
    }
    freed += sweep.reclaim(&s, &s.home().join("emulator.log"), "emulator.log");
    for avd in avd_dirs(&s)? {
        let name = avd
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        for f in [
            "multiinstance.lock",
            "hardware-qemu.ini.lock",
            "tmpAdbCmds",
            "cache.img",
            "cache.img.qcow2",
        ] {
            freed += sweep.reclaim(&s, &avd.join(f), &format!("avd/{name}/{f}"));
        }
    }
    println!("  {:─<54}", "");
    println!("  freed (safe): {}", emulator::human_bytes(freed));

    if reset || images {
        if !opts.yes && !dry {
            println!("\nDEEP actions need --yes (or --dry-run to preview) — nothing deep removed.");
        } else {
            println!("\nDEEP:");
            let mut deep_freed: u64 = 0;
            if reset {
                // An AVD left aside by a cut replacement is put back by the next `up`.
                let aside = avd_home_dirs(&s, ".avd.previous")?;
                for avd in avd_dirs(&s)?.into_iter().chain(aside) {
                    let name = avd
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned();
                    deep_freed += sweep.reclaim(
                        &s,
                        &avd.join("userdata-qemu.img.qcow2"),
                        &format!(
                            "avd/{name}/userdata-qemu.img.qcow2 (FACTORY RESET, no re-download)"
                        ),
                    );
                    deep_freed +=
                        sweep.reclaim(&s, &avd.join("snapshots"), &format!("avd/{name}/snapshots"));
                }
            }
            if images {
                match stale_images(&s) {
                    Ok(stale) => {
                        for img in stale {
                            deep_freed += sweep.reclaim(
                                &s,
                                &s.sdk_root().join(&img),
                                &format!("sdk/{img} (STALE IMAGE, re-download on next use)"),
                            );
                        }
                    }
                    Err(e) => sweep.fail(format!("no system image was pruned: {e:#}")),
                }
            }
            println!("  {:─<54}", "");
            println!("  freed (deep): {}", emulator::human_bytes(deep_freed));
            freed += deep_freed;
        }
    }

    if opts.legacy {
        if opts.yes || dry {
            freed += clean_legacy_android(&mut sweep)?;
        } else {
            println!(
                "\n--legacy needs --yes (or --dry-run to preview) — ~/.android was not touched."
            );
        }
    }

    println!(
        "\ntotal {}: {}",
        if dry { "would free" } else { "freed" },
        emulator::human_bytes(freed)
    );
    list_skipped_user_files(&s)?;
    if !sweep.failed.is_empty() {
        bail!("autoclean is incomplete:\n  {}", sweep.failed.join("\n  "));
    }
    Ok(())
}

/// One `autoclean` pass: removes entries, or only names them in a dry run, and
/// remembers what could not be removed.
struct Sweep {
    dry: bool,
    failed: Vec<String>,
}

impl Sweep {
    fn fail(&mut self, why: String) {
        println!("  ⚠️  {why}");
        self.failed.push(why);
    }

    /// Reclaim an entry of the andro home. One reached through a symlink is
    /// somewhere else, whatever its path says: it stays.
    fn reclaim(&mut self, s: &Sdk, p: &Path, label: &str) -> u64 {
        if p.exists() && !s.owns(p) {
            println!("  {label:<48} left alone (behind a symlink)");
            return 0;
        }
        self.remove(p, label)
    }

    /// Print the size, delete (file or dir) unless dry, return the bytes freed.
    fn remove(&mut self, p: &Path, label: &str) -> u64 {
        if !p.exists() {
            return 0;
        }
        let sz = path_size(p);
        if !self.dry
            && let Err(e) = provision::remove_entry(p)
        {
            self.fail(format!("{label}: {e:#}"));
            return 0;
        }
        let verb = if self.dry { "would remove" } else { "removed" };
        println!("  {label:<48} {:>10}   {verb}", emulator::human_bytes(sz));
        sz
    }
}

/// Recursive on-disk size of a file or directory (follows no symlinks).
fn path_size(p: &Path) -> u64 {
    let Ok(md) = fs::symlink_metadata(p) else {
        return 0;
    };
    if md.is_dir() {
        fs::read_dir(p)
            .map(|rd| rd.flatten().map(|e| path_size(&e.path())).sum())
            .unwrap_or(0)
    } else {
        md.len()
    }
}

/// The `<name>.avd` directories under `~/.andro/avd`, symlinked ones included:
/// what they reference counts, though nothing in them is deleted.
fn avd_dirs(s: &Sdk) -> Result<Vec<PathBuf>> {
    avd_home_dirs(s, ".avd")
}

/// The directories under `~/.andro/avd` with a name that ends so.
/// A folder that is there and cannot be read is an error, not an empty one.
fn avd_home_dirs(s: &Sdk, suffix: &str) -> Result<Vec<PathBuf>> {
    let dir = s.avd_home();
    let failed = || format!("cannot tell which AVDs {} holds", dir.display());
    let entries = match fs::read_dir(&dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries.with_context(failed)?,
    };
    let mut dirs = Vec::new();
    for entry in entries {
        let path = entry.with_context(failed)?.path();
        let named = path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().ends_with(suffix));
        if named && path.is_dir() {
            dirs.push(path);
        }
    }
    Ok(dirs)
}

/// Installed system images not referenced by any AVD's `config.ini` — prunable.
/// An AVD whose image cannot be read may use any of them, so that is an error.
fn stale_images(s: &Sdk) -> Result<Vec<String>> {
    let root = s.sdk_root().join("system-images");
    let mut installed = Vec::new();
    // structure: system-images/<api>/<tag>/<abi>/
    for api in read_subdirs(&root) {
        for tag in read_subdirs(&api) {
            for abi in read_subdirs(&tag) {
                if let Ok(rel) = abi.strip_prefix(s.sdk_root()) {
                    installed.push(rel.to_string_lossy().replace('\\', "/"));
                }
            }
        }
    }
    let sdk_root = format!("{}/", s.sdk_root().display());
    let mut referenced = Vec::new();
    // An interrupted replacement left the old AVD aside: the next `up` puts it back.
    let aside = avd_home_dirs(s, ".avd.previous")?;
    for avd in avd_dirs(s)?.into_iter().chain(aside) {
        let ini = fs::read_to_string(avd.join("config.ini")).unwrap_or_default();
        let image = emulator::parse_image_sysdir(&ini)
            .with_context(|| format!("{} does not say which one it uses", avd.display()))?;
        referenced.push(image.strip_prefix(&sdk_root).unwrap_or(&image).to_string());
    }
    Ok(emulator::unreferenced_images(&installed, &referenced))
}

fn read_subdirs(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect()
        })
        .unwrap_or_default()
}

/// Home-root entries that andro did not create (e.g. stray screenshots), sorted.
fn foreign_entries(s: &Sdk) -> Result<Vec<String>> {
    const ANDRO: [&str; 8] = [
        "sdk",
        "avd",
        "jdk",
        "home",
        "tmp",
        ".extract",
        "emulator.log",
        "bundletool.jar",
    ];
    let mut foreign = Vec::new();
    for e in fs::read_dir(s.home()).with_context(|| format!("read {}", s.home().display()))? {
        let name = e?.file_name().to_string_lossy().into_owned();
        if !ANDRO.contains(&name.as_str()) {
            foreign.push(name);
        }
    }
    foreign.sort();
    Ok(foreign)
}

/// List what isn't andro-managed so the user sees it was protected, never deleted.
fn list_skipped_user_files(s: &Sdk) -> Result<()> {
    let skipped = foreign_entries(s)?;
    if !skipped.is_empty() {
        println!("\nskipped (not andro-managed — left untouched):");
        for n in skipped {
            println!("  {n}");
        }
    }
    Ok(())
}

/// Opt-in cleanup of the pre-containment leak in the real `~/.android` — only if
/// every entry there is andro-attributable (never touch a shared dir).
fn clean_legacy_android(sweep: &mut Sweep) -> Result<u64> {
    let Some(dir) = dirs::home_dir().map(|h| h.join(".android")) else {
        return Ok(0);
    };
    if !dir.exists() {
        return Ok(0);
    }
    let Some(entries) = legacy_residue(&dir)? else {
        println!(
            "\n⚠️  {} holds non-andro files — left untouched. Remove manually if intended.",
            dir.display()
        );
        return Ok(0);
    };
    println!("\nLEGACY ~/.android (andro-only residue):");
    let mut freed = 0;
    for name in &entries {
        freed += sweep.remove(&dir.join(name), &format!("~/.android/{name}"));
    }
    Ok(freed)
}

/// The entries of `~/.android` when all of them are andro's residue. A known name
/// on another kind of entry (a directory called `userid`, a symlink) is not ours.
fn legacy_residue(dir: &Path) -> Result<Option<Vec<String>>> {
    if dir.is_symlink() {
        return Ok(None);
    }
    let mut names = Vec::new();
    for e in fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let e = e?;
        let name = e.file_name().to_string_lossy().into_owned();
        let kind = e.file_type()?;
        let expected = if name == "cache" {
            kind.is_dir()
        } else {
            kind.is_file()
        };
        if !expected {
            return Ok(None);
        }
        names.push(name);
    }
    Ok(emulator::android_residue_is_andro_only(&names).then_some(names))
}

/// `andro logcat` — stream adb logcat. `--clear` empties the buffer first;
/// `--dump` grabs the current buffer once and exits (CI-friendly).
pub fn logcat(cfg: &Config, dump: bool, clear: bool) -> Result<()> {
    let s = device(cfg)?;
    if clear {
        clear_log(&s);
    }
    if dump {
        let out = s
            .adb_capture(&["logcat", "-d"])
            .context("adb logcat -d failed")?;
        println!("{out}");
        return Ok(());
    }
    let status = s
        .command(&s.adb())
        .arg("logcat")
        .status()
        .context("failed to run adb logcat")?;
    if !status.success() {
        bail!("adb logcat exited with an error");
    }
    Ok(())
}

/// `andro doctor` — environment + resolved config.
pub fn doctor(cfg: &Config) -> Result<()> {
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    println!("os/arch: {os} / {arch}");
    if os != "macos" {
        println!("⚠️  andro's native emulator needs macOS (Hypervisor.framework).");
    } else if arch == "aarch64" {
        println!("✅ Apple Silicon — arm64 images run natively via HVF");
    } else {
        println!("ℹ️  Intel Mac — will use x86_64 images");
    }
    if let Some(hv) = hv_support() {
        println!(
            "{} Hypervisor.framework: {}",
            if hv { "✅" } else { "❌" },
            if hv { "available" } else { "unavailable" }
        );
    }
    println!("home:    {}", cfg.home.display());
    println!(
        "api:     {}   profile: {:?}   device: {}",
        cfg.api, cfg.profile, cfg.device
    );
    println!("image:   {}", cfg.image());
    let s = sdk(cfg);
    println!(
        "jdk:     {}",
        if s.java().exists() {
            "installed"
        } else {
            "missing (downloaded on first run)"
        }
    );
    println!(
        "sdk:     {}",
        if s.sdkmanager().exists() {
            "installed"
        } else {
            "missing (downloaded on first run)"
        }
    );
    println!(
        "bundletool: {}",
        if s.bundletool_jar().exists() {
            "installed"
        } else {
            "missing (downloaded on first .aab)"
        }
    );
    println!(
        "adb port: {} (dedicated — andro's device isn't on the global 5037)",
        crate::sdk::ADB_SERVER_PORT
    );
    warn_legacy_residue();
    Ok(())
}

/// Note pre-containment andro residue in the real `~/.android`. Only flags the
/// actionable case (purely andro-attributable → safe to sweep); stays quiet when
/// the dir is shared with other tools, since the env fix already stops new writes.
fn warn_legacy_residue() {
    let Some(dir) = dirs::home_dir().map(|h| h.join(".android")) else {
        return;
    };
    if let Ok(Some(_)) = legacy_residue(&dir) {
        println!(
            "⚠️  legacy andro residue in {} — `andro autoclean --legacy --yes` removes it",
            dir.display()
        );
    }
}

/// `sysctl kern.hv_support` → Some(true/false) on macOS, None elsewhere.
fn hv_support() -> Option<bool> {
    if std::env::consts::OS != "macos" {
        return None;
    }
    let out = std::process::Command::new("sysctl")
        .args(["-n", "kern.hv_support"])
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&out.stdout).trim() == "1")
}
