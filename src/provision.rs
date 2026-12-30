//! Self-contained provisioning of `~/.andro`: download a JDK, the Android SDK
//! (command-line tools + platform-tools + emulator + a system image), create an
//! AVD, and boot the emulator. No brew, nothing installed system-wide.

use std::fs;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

use crate::config::Config;
use crate::emulator::{self, Device};
use crate::output::note;
use crate::sdk::{self, Profile, Sdk};

const CMDLINE_TOOLS_URL_DEFAULT: &str =
    "https://dl.google.com/android/repository/commandlinetools-mac-11076708_latest.zip";
const BOOT_TIMEOUT: Duration = Duration::from_secs(300);
const POLL: Duration = Duration::from_secs(3);

fn run_checked(mut cmd: Command, what: &str) -> Result<()> {
    let status = cmd
        .status()
        .with_context(|| format!("failed to spawn: {what}"))?;
    if !status.success() {
        bail!("{what} failed (exit {:?})", status.code());
    }
    Ok(())
}

/// Download to a side file first: a cut transfer must not pass for the real file
/// on the next run, which only looks whether it is there.
fn download(url: &str, dest: &Path) -> Result<()> {
    let mut part = dest.as_os_str().to_owned();
    part.push(".part");
    let mut c = Command::new("curl");
    c.args(["-fL", "--retry", "3", "-o"]).arg(&part).arg(url);
    run_checked(c, &format!("download {url}"))?;
    fs::rename(&part, dest).with_context(|| format!("download {url}"))
}

/// Run the whole chain: JDK → SDK → AVD → boot, and aim at that emulator. A device
/// the user named is there already: only wait for it.
pub fn up(sdk: &Sdk, cfg: &Config) -> Result<Sdk> {
    if cfg.serial.is_some() {
        let device = on_device(sdk, cfg)?;
        check_running_profile(&device, cfg)?;
        return wait_ready(&device, BOOT_TIMEOUT, false);
    }
    check_running_profile(&on_emulator(sdk, cfg)?, cfg)?;
    ensure_jdk(sdk, std::env::consts::ARCH)?;
    ensure_sdk(sdk, &cfg.image())?;
    ensure_avd(sdk, cfg)?;
    boot(sdk, cfg)
}

pub fn ensure_jdk(sdk: &Sdk, arch: &str) -> Result<()> {
    if sdk.java().exists() {
        return Ok(());
    }
    fs::create_dir_all(sdk.tmp_dir())?;
    let tar = sdk.tmp_dir().join("jdk.tar.gz");
    note!("⬇️  downloading JDK 17…");
    download(&sdk::jdk_url(arch), &tar)?;
    // Unpacked aside: cut half way (a full disk, Ctrl-C), it would hold a `java`
    // that passes for the whole JDK on the next run.
    let jdk_dir = sdk.home().join("jdk");
    let part = jdk_dir.join("unpacking");
    remove_entry(&part)?;
    fs::create_dir_all(&part)?;
    let mut c = Command::new("tar");
    c.arg("-xzf")
        .arg(&tar)
        .arg("-C")
        .arg(&part)
        .args(["--strip-components", "1"]);
    run_checked(c, "extract JDK")?;
    remove_entry(&jdk_dir.join("Contents"))?;
    move_entry(&part.join("Contents"), &jdk_dir.join("Contents"))?;
    remove_entry(&part)?;
    let _ = fs::remove_file(&tar);
    Ok(())
}

/// Download bundletool's jar on demand. Called lazily from the `.aab` install path
/// (not from [`up`]) so users who never install a bundle don't pay the download.
/// Idempotent: a present jar is a no-op.
pub fn ensure_bundletool(sdk: &Sdk) -> Result<()> {
    if sdk.bundletool_jar().exists() {
        return Ok(());
    }
    fs::create_dir_all(sdk.home())?;
    note!("⬇️  downloading bundletool…");
    download(&sdk::bundletool_url(), &sdk.bundletool_jar())
}

pub fn ensure_sdk(sdk: &Sdk, image: &str) -> Result<()> {
    let image_dir = sdk.sdk_root().join(image.replace(';', "/"));
    if sdk.adb().exists() && sdk.emulator_bin().exists() && image_dir.exists() {
        return Ok(());
    }
    if !sdk.sdkmanager().exists() {
        note!("⬇️  downloading Android command-line tools…");
        fs::create_dir_all(sdk.tmp_dir())?;
        let zip = sdk.tmp_dir().join("cmdline-tools.zip");
        let url = std::env::var("ANDRO_CMDLINE_TOOLS_URL")
            .unwrap_or_else(|_| CMDLINE_TOOLS_URL_DEFAULT.to_string());
        download(&url, &zip)?;
        let dest = sdk.sdk_root().join("cmdline-tools");
        fs::create_dir_all(&dest)?;
        let mut c = Command::new("unzip");
        c.arg("-q").arg("-o").arg(&zip).arg("-d").arg(&dest);
        run_checked(c, "unzip cmdline-tools")?;
        // the zip extracts to cmdline-tools/cmdline-tools/* — move it to /latest
        let extracted = dest.join("cmdline-tools");
        let latest = dest.join("latest");
        if extracted.exists() {
            let _ = fs::remove_dir_all(&latest);
            fs::rename(&extracted, &latest).context("move cmdline-tools to latest")?;
        }
        let _ = fs::remove_file(&zip);
    }
    accept_licenses(sdk);
    note!("⬇️  installing platform-tools, emulator and system image (can take a while)…");
    let mut c = sdk.command(&sdk.sdkmanager());
    c.arg(format!("--sdk_root={}", sdk.sdk_root().display()))
        .arg("platform-tools")
        .arg("emulator")
        .arg(image);
    run_checked(c, "sdkmanager install")
}

fn accept_licenses(sdk: &Sdk) {
    let child = sdk
        .command(&sdk.sdkmanager())
        .arg(format!("--sdk_root={}", sdk.sdk_root().display()))
        .arg("--licenses")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Ok(mut child) = child {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all("y\n".repeat(50).as_bytes());
        }
        let _ = child.wait();
    }
}

/// Create the AVD if missing, or recreate it when `--api`/`--device`/the image
/// tag no longer match what it was created with.
///
/// Existence alone used to be the whole check, so changing `--api` silently did
/// nothing: `andro --api 36 run app.apk` kept booting the android-34 AVD created
/// by an earlier run. An AVD is disposable by design (the SDK image it points at
/// is not re-downloaded), so recreating it is the right answer — but the old one
/// only goes once its replacement exists.
pub fn ensure_avd(sdk: &Sdk, cfg: &Config) -> Result<()> {
    let name = cfg.profile.avd_name();
    let avd = AvdFiles::new(sdk, name);
    if avd.is_aside() {
        require_stopped(sdk)?;
        note!("♻️  putting back AVD '{name}', its replacement was interrupted");
        avd.put_back()?;
    }
    if avd.ini.exists() {
        let text = fs::read_to_string(avd.dir.join("config.ini")).unwrap_or_default();
        let want_sysdir = cfg.image().replace(';', "/");
        if emulator::avd_matches(&text, &want_sysdir, &cfg.device) {
            return Ok(());
        }
        let had = emulator::avd_label_from_config(&text);
        let want = emulator::avd_label(&want_sysdir, &cfg.device);
        require_stopped(sdk).with_context(|| {
            format!(
                "AVD '{name}' is {had} but {want} was requested — \
                 run `andro stop` first so it can be recreated"
            )
        })?;
        note!("♻️  recreating AVD '{name}' ({had} → {want}), its apps and data go with it…");
        return replace_avd(sdk, cfg, &avd);
    }
    avd.drop_half_made(sdk)?;
    create_avd(sdk, cfg)
}

/// Create the new AVD with the old one moved aside, and bring the old one back
/// if that fails (an unknown `--device`, a missing image).
fn replace_avd(sdk: &Sdk, cfg: &Config, avd: &AvdFiles) -> Result<()> {
    if !sdk.owns(&sdk.avd_home()) {
        bail!(
            "{} is a symlink, and andro deletes nothing through one — \
             remove the AVD there yourself, then try again",
            sdk.avd_home().display()
        );
    }
    let made = avd.set_aside().and_then(|()| create_avd(sdk, cfg));
    if let Err(e) = made {
        avd.put_back()?;
        return Err(e.context("the AVD could not be recreated, the existing one was kept"));
    }
    avd.drop_aside(sdk)
}

/// The two entries that make an AVD, and the names they wait under while a
/// replacement is created.
struct AvdFiles {
    dir: PathBuf,
    ini: PathBuf,
    old_dir: PathBuf,
    old_ini: PathBuf,
}

impl AvdFiles {
    fn new(sdk: &Sdk, name: &str) -> Self {
        let at = |file: String| sdk.avd_home().join(file);
        Self {
            dir: at(format!("{name}.avd")),
            ini: at(format!("{name}.ini")),
            old_dir: at(format!("{name}.avd.previous")),
            old_ini: at(format!("{name}.ini.previous")),
        }
    }

    fn is_aside(&self) -> bool {
        fs::symlink_metadata(&self.old_dir).is_ok() || fs::symlink_metadata(&self.old_ini).is_ok()
    }

    /// Remove what a first creation left when it was cut before its `.ini`: avdmanager
    /// refuses a directory that is in the way. One that was booted holds data, so it
    /// stays, for the user to decide.
    fn drop_half_made(&self, sdk: &Sdk) -> Result<()> {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return Ok(());
        };
        let booted = entries.flatten().any(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.starts_with("userdata-qemu.img") || name.starts_with("hardware-qemu.ini")
        });
        if booted || !sdk.owns(&self.dir) {
            return Ok(());
        }
        remove_entry(&self.dir)
    }

    /// The `.ini` goes first: a lone `.ini.previous` then always means that the
    /// directory in place is still the old one.
    fn set_aside(&self) -> Result<()> {
        move_entry(&self.ini, &self.old_ini)?;
        move_entry(&self.dir, &self.old_dir)
    }

    fn put_back(&self) -> Result<()> {
        let keep = || format!("the previous AVD is kept in {}", self.old_dir.display());
        if fs::symlink_metadata(&self.old_dir).is_ok() {
            remove_entry(&self.dir).with_context(keep)?;
            move_entry(&self.old_dir, &self.dir).with_context(keep)?;
        }
        move_entry(&self.old_ini, &self.ini).with_context(keep)
    }

    /// Out of the way in one step, then deleted: a half-deleted AVD must never be
    /// put back.
    fn drop_aside(&self, sdk: &Sdk) -> Result<()> {
        let trash = sdk
            .tmp_dir()
            .join(format!("old-avd-{}", std::process::id()));
        if move_entry(&self.old_dir, &trash).is_ok() {
            remove_entry(&trash)?;
        } else {
            remove_entry(&self.old_dir)?;
        }
        remove_entry(&self.old_ini)
    }
}

/// Rename; an entry that is not there is fine.
fn move_entry(from: &Path, to: &Path) -> Result<()> {
    if fs::symlink_metadata(from).is_err() {
        return Ok(());
    }
    fs::rename(from, to).with_context(|| format!("move {}", from.display()))
}

/// Remove a file or a directory. A symlink goes, what it points to stays. An
/// entry that is not there is fine.
pub fn remove_entry(path: &Path) -> Result<()> {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    if meta.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
    .with_context(|| format!("remove {}", path.display()))
}

fn create_avd(sdk: &Sdk, cfg: &Config) -> Result<()> {
    fs::create_dir_all(sdk.avd_home())?;
    note!("🛠  creating AVD '{}'…", cfg.profile.avd_name());
    let mut child = sdk
        .command(&sdk.avdmanager())
        .args([
            "create",
            "avd",
            "-n",
            cfg.profile.avd_name(),
            "-k",
            &cfg.image(),
            "--device",
            &cfg.device,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawn avdmanager")?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(b"no\n");
    }
    let out = child.wait_with_output().context("avdmanager create")?;
    if !out.status.success() {
        bail!(
            "avdmanager create failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let made = AvdFiles::new(sdk, cfg.profile.avd_name());
    if !made.ini.exists() || !made.dir.join("config.ini").exists() {
        bail!(
            "avdmanager reported success but created no AVD in {}",
            sdk.avd_home().display()
        );
    }
    Ok(())
}

/// The devices attached to andro's adb server. Without an adb there are none.
pub fn devices(sdk: &Sdk) -> Result<Vec<Device>> {
    if !sdk.adb().exists() {
        return Ok(Vec::new());
    }
    let out = sdk.adb_capture(&["devices"])?;
    emulator::parse_devices(&out).context("`adb devices` listed nothing")
}

/// Aim at the device the user named, or at the only one attached.
///
/// Decided once, before the command does anything: every adb call then names that
/// serial, so a device plugged in or out meanwhile cannot take its place.
pub fn on_device(sdk: &Sdk, cfg: &Config) -> Result<Sdk> {
    if let Some(serial) = &cfg.serial {
        return on_named(sdk, serial);
    }
    match devices(sdk).as_deref() {
        // adb may not have found the emulator yet: a phone is then not the only one.
        Ok([one]) if !one.is_emulator() && avd_holder(sdk).is_some() => bail!(
            "the emulator runs but is not attached to adb yet — wait for it, or choose a \
             device with `-s <serial>` or ANDROID_SERIAL:{}",
            listing(std::slice::from_ref(one))
        ),
        Ok([one]) => Ok(sdk.aimed_at(&one.serial)),
        Ok(several @ [_, _, ..]) => Err(ambiguous(several)),
        // The command gets adb's own error, and adb does not choose among several.
        Ok([]) | Err(_) => Ok(sdk.clone()),
    }
}

/// Like [`on_device`] for what only an emulator can do: other devices do not count.
/// Aims at none when no emulator is attached, or when adb does not answer.
pub fn on_emulator(sdk: &Sdk, cfg: &Config) -> Result<Sdk> {
    if let Some(serial) = &cfg.serial {
        if !serial.starts_with("emulator-") {
            bail!("'{serial}' (from -s or ANDROID_SERIAL) is not an emulator");
        }
        return on_named(sdk, serial);
    }
    Ok(attached_emulator(sdk)?.unwrap_or_else(|| sdk.clone()))
}

/// The attached emulator, in whatever state. Several are an error.
fn attached_emulator(sdk: &Sdk) -> Result<Option<Sdk>> {
    let mut found = devices(sdk).unwrap_or_default();
    found.retain(Device::is_emulator);
    match &found[..] {
        [] => Ok(None),
        [one] => Ok(Some(sdk.aimed_at(&one.serial))),
        several => Err(ambiguous(several)),
    }
}

fn on_named(sdk: &Sdk, serial: &str) -> Result<Sdk> {
    if !sdk.adb().exists() {
        bail!(
            "no adb in {} yet to reach '{serial}' — run `andro up` once without -s and \
             ANDROID_SERIAL",
            sdk.home().display()
        );
    }
    let all = devices(sdk).with_context(|| format!("could not look for '{serial}'"))?;
    let named: Vec<&Device> = all.iter().filter(|d| d.serial == serial).collect();
    match named[..] {
        [one] if one.is_online() => Ok(sdk.aimed_at(serial)),
        [one] => bail!(
            "'{serial}' (from -s or ANDROID_SERIAL) cannot be used: adb sees it as {}",
            one.state
        ),
        [] => bail!(
            "'{serial}' (from -s or ANDROID_SERIAL) is not attached. Attached devices:{}",
            listing(&all)
        ),
        _ => bail!("several devices have the serial '{serial}'"),
    }
}

fn ambiguous(devices: &[Device]) -> anyhow::Error {
    anyhow!(
        "several devices are attached — choose one with `-s <serial>` or ANDROID_SERIAL:{}",
        listing(devices)
    )
}

fn listing(devices: &[Device]) -> String {
    if devices.is_empty() {
        return " none".into();
    }
    devices
        .iter()
        .map(|d| format!("\n  {:<24} {}", d.serial, d.state))
        .collect()
}

/// What andro knows about the emulator.
#[derive(Debug, PartialEq, Eq)]
pub enum EmulatorState {
    Stopped,
    /// Attached to adb and answering.
    Online,
    /// There, but adb cannot talk to it (`offline` while it boots or hangs).
    Unreachable(String),
    /// adb gave no answer. Not the same as stopped: nothing may be deleted.
    Unknown(String),
}

/// Ask adb which emulators are attached, then check that no emulator process
/// still holds one of andro's AVDs. Without an adb andro never started any. An
/// `sdk` aimed at one emulator asks about that one only.
pub fn emulator_state(sdk: &Sdk) -> EmulatorState {
    let mut attached = match devices(sdk) {
        Ok(devices) => devices,
        Err(e) => return EmulatorState::Unknown(format!("{e:#}")),
    };
    attached.retain(Device::is_emulator);
    let (asked, others): (Vec<_>, Vec<_>) = attached
        .into_iter()
        .partition(|d| sdk.serial().is_none_or(|s| s == d.serial));
    if asked.iter().any(Device::is_online) {
        return EmulatorState::Online;
    }
    if let Some(one) = asked.first() {
        return EmulatorState::Unreachable(format!("adb sees it as {}", one.state));
    }
    if !others.is_empty() {
        // The process that holds an AVD may be one of these: it proves nothing.
        return EmulatorState::Stopped;
    }
    match avd_holder(sdk) {
        Some(pid) => EmulatorState::Unreachable(format!("process {pid} still holds its AVD")),
        None => EmulatorState::Stopped,
    }
}

/// Fail unless the emulator is known to be stopped. Everything that deletes or
/// replaces the emulator's files goes through here.
pub fn require_stopped(sdk: &Sdk) -> Result<()> {
    match emulator_state(sdk) {
        EmulatorState::Stopped => Ok(()),
        EmulatorState::Online => bail!("the emulator is running"),
        EmulatorState::Unreachable(why) => bail!("an emulator is there but not usable ({why})"),
        EmulatorState::Unknown(why) => {
            bail!("could not tell whether the emulator is running ({why})")
        }
    }
}

/// The live emulator process that holds one of andro's AVDs, if any. The emulator
/// writes its pid in the lock; after a crash that pid is dead, or is another
/// program's. Reads only, so a dry run can use it.
pub fn avd_holder(sdk: &Sdk) -> Option<u32> {
    fs::read_dir(sdk.avd_home())
        .ok()?
        .flatten()
        .find_map(|avd| {
            let lock = avd.path().join("hardware-qemu.ini.lock");
            // The pid may end with a newline or, written as a C string, a NUL.
            let text = fs::read_to_string(lock).ok()?;
            let pid: u32 = text
                .trim_matches(|c: char| !c.is_ascii_digit())
                .parse()
                .ok()?;
            let ps = Command::new("ps")
                .args(["-p", &pid.to_string(), "-o", "command="])
                .output()
                .ok()?;
            let command = String::from_utf8_lossy(&ps.stdout);
            (command.contains("qemu") || command.contains("emulator")).then_some(pid)
        })
}

/// True if the booted property is set.
pub fn is_booted(sdk: &Sdk) -> bool {
    sdk.adb_try(&["shell", "getprop", "sys.boot_completed"])
        .map(|o| emulator::boot_completed(&o))
        .unwrap_or(false)
}

/// Name of the AVD currently attached to andro's adb server, if any.
/// Asks the emulator console directly (`adb emu avd name`).
pub fn running_avd_name(sdk: &Sdk) -> Option<String> {
    sdk.adb_try(&["emu", "avd", "name"])
        .as_deref()
        .and_then(emulator::parse_avd_name)
}

/// Refuse to drive an emulator that belongs to the other profile.
///
/// `boot` short-circuits on `is_booted`, which only asks "is *something*
/// booted?". With `andro-tv` up, a plain `andro run app.apk` would happily
/// install and launch the phone app on the TV emulator. andro runs one emulator
/// at a time, so the honest answer is to stop first. An emulator andro did not
/// create is the user's choice when it was named.
fn check_running_profile(sdk: &Sdk, cfg: &Config) -> Result<()> {
    let want = cfg.profile.avd_name();
    let andros = [Profile::Phone, Profile::Tv].map(Profile::avd_name);
    if let Some(running) = running_avd_name(sdk)
        && running != want
        && (cfg.serial.is_none() || andros.contains(&running.as_str()))
    {
        bail!(
            "emulator '{running}' is running but profile {:?} (AVD '{want}') was requested — \
             run `andro stop` first",
            cfg.profile
        );
    }
    Ok(())
}

/// Boot andro's emulator unless it runs already, and aim at it.
pub fn boot(sdk: &Sdk, cfg: &Config) -> Result<Sdk> {
    let running = on_emulator(sdk, cfg)?;
    check_running_profile(&running, cfg)?;
    if running.serial().is_some() && is_booted(&running) {
        wait_for_package_manager(&running, Instant::now(), BOOT_TIMEOUT)?;
        return Ok(running);
    }
    let mut child: Option<Child> = None;
    let state = emulator_state(sdk);
    if let EmulatorState::Unknown(why) = &state {
        bail!("could not tell whether the emulator is running ({why})");
    }
    if state == EmulatorState::Stopped {
        clear_stale_locks(sdk, cfg);
        enable_hw_keyboard(sdk, cfg);
        note!("🚀 booting emulator ({})…", cfg.profile.avd_name());
        let log = sdk.home().join("emulator.log");
        let mut c = sdk.command(&sdk.emulator_bin());
        // In a group of its own: Ctrl-C on what a script runs next must not reach it.
        c.args(boot_args(cfg)).stdin(Stdio::null()).process_group(0);
        if let Ok(f) = fs::File::create(&log)
            && let Ok(f2) = f.try_clone()
        {
            c.stdout(Stdio::from(f)).stderr(Stdio::from(f2));
        }
        // Detached, but keep the handle: watching it lets us fail fast (with the
        // emulator log) instead of polling a dead process until BOOT_TIMEOUT.
        child = Some(c.spawn().context("failed to launch emulator")?);
    }
    let ready = wait_ready_with(sdk, BOOT_TIMEOUT, false, child.as_mut())?;
    // One that was still starting could not tell its name before.
    check_running_profile(&ready, cfg)?;
    Ok(ready)
}

/// Emulator launch flags. Cold boot by default (`-no-snapshot`) to keep a clean
/// device each run; `--snapshot` drops it so quickboot persists for fast reboots.
fn boot_args(cfg: &Config) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-avd".into(),
        cfg.profile.avd_name().into(),
        "-no-boot-anim".into(),
        "-no-audio".into(),
        "-gpu".into(),
        "auto".into(),
    ];
    if !cfg.boot.snapshot {
        args.push("-no-snapshot".into());
    }
    if cfg.boot.no_window {
        args.push("-no-window".into());
    }
    if let Some(cores) = cfg.boot.cores {
        args.push("-cores".into());
        args.push(cores.to_string());
    }
    if let Some(mem) = cfg.boot.memory {
        args.push("-memory".into());
        args.push(mem.to_string());
    }
    args
}

/// Make the AVD type from the host (Mac) keyboard. avdmanager's device profiles
/// leave `hw.keyboard=no` in the generated `config.ini`, which drops physical
/// key events; patch it to `yes` in place before booting. Idempotent and applied
/// on every cold boot so AVDs created by an older andro heal automatically. The
/// on-screen keyboard is unaffected — the images keep `show_ime_with_hard_keyboard=1`.
/// Best-effort: a missing/unwritable config.ini just leaves the AVD as-is.
fn enable_hw_keyboard(sdk: &Sdk, cfg: &Config) {
    let config = sdk
        .avd_home()
        .join(format!("{}.avd", cfg.profile.avd_name()))
        .join("config.ini");
    if let Ok(text) = fs::read_to_string(&config)
        && let Some(patched) = emulator::with_hw_keyboard_enabled(&text)
    {
        let _ = fs::write(&config, patched);
    }
}

/// Remove stale AVD lock files left by a crashed emulator. Only safe because the
/// caller already checked the emulator is NOT running; clears the spurious
/// "AVD is already in use" error so the next boot just works.
fn clear_stale_locks(sdk: &Sdk, cfg: &Config) {
    let avd = sdk
        .avd_home()
        .join(format!("{}.avd", cfg.profile.avd_name()));
    for lock in ["multiinstance.lock", "hardware-qemu.ini.lock"] {
        let lock = avd.join(lock);
        if sdk.owns(&lock) {
            let _ = fs::remove_file(lock);
        }
    }
}

/// Block until the emulator is ready: `sys.boot_completed` → (unless `boot_only`)
/// PackageManager answers. `timeout` covers both, and running out of it is an
/// error. Does NOT boot — waits for the device `sdk` is aimed at, else for the
/// emulator, and aims at it. Exposed for `andro wait`.
pub fn wait_ready(sdk: &Sdk, timeout: Duration, boot_only: bool) -> Result<Sdk> {
    wait_ready_with(sdk, timeout, boot_only, None)
}

/// The polling loop behind [`wait_ready`], optionally watching the emulator
/// process we just spawned.
///
/// No `adb wait-for-device` here: that call blocks forever when nothing is
/// attached, which silently swallowed the timeout. `adb shell getprop` fails
/// immediately without a device, so plain polling honours the deadline.
fn wait_ready_with(
    sdk: &Sdk,
    timeout: Duration,
    boot_only: bool,
    mut child: Option<&mut Child>,
) -> Result<Sdk> {
    let start = Instant::now();
    loop {
        // An emulator only has a serial once it is attached.
        let device = match sdk.serial() {
            Some(_) => Some(sdk.clone()),
            None => attached_emulator(sdk)?,
        };
        if let Some(device) = device
            && is_booted(&device)
        {
            note!("✅ {} booted", name(&device));
            if !boot_only {
                wait_for_package_manager(&device, start, timeout)?;
            }
            return Ok(device);
        }
        // A crashed emulator (bad AVD, missing image, KVM/HVF trouble) would
        // otherwise keep us polling for the full timeout. Only a non-zero exit
        // is fatal: a launcher that hands off and exits 0 stays a normal boot.
        if let Some(c) = child.as_deref_mut()
            && let Ok(Some(status)) = c.try_wait()
        {
            if !status.success() {
                bail!(
                    "emulator exited early (status {:?}) — last lines of {}:\n{}",
                    status.code(),
                    sdk.home().join("emulator.log").display(),
                    emulator_log_tail(sdk)
                );
            }
            child = None;
        }
        if !pause(start, timeout) {
            bail!(
                "{} did not become ready within {}s",
                name(sdk),
                timeout.as_secs()
            );
        }
    }
}

fn name(sdk: &Sdk) -> &str {
    sdk.serial().unwrap_or("emulator")
}

/// Sleep until the next poll, never past the deadline. False once it is reached.
fn pause(start: Instant, timeout: Duration) -> bool {
    let left = timeout.saturating_sub(start.elapsed());
    if left.is_zero() {
        return false;
    }
    sleep(POLL.min(left));
    true
}

/// Last few lines of `~/.andro/emulator.log`, for a crash message that says why.
fn emulator_log_tail(sdk: &Sdk) -> String {
    const LINES: usize = 20;
    match fs::read_to_string(sdk.home().join("emulator.log")) {
        Ok(text) => {
            let all: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
            let tail = &all[all.len().saturating_sub(LINES)..];
            if tail.is_empty() {
                "(log is empty)".to_string()
            } else {
                tail.join("\n")
            }
        }
        Err(_) => "(no emulator log)".to_string(),
    }
}

/// `sys.boot_completed=1` fires before PackageManager is fully up, so installing
/// right after boot can flake. Poll until `cmd package` answers; an emulator that
/// never gets there is not ready.
fn wait_for_package_manager(sdk: &Sdk, start: Instant, timeout: Duration) -> Result<()> {
    loop {
        if let Some(out) = sdk.adb_try(&["shell", "cmd", "package", "list", "packages"])
            && emulator::package_manager_ready(&out)
        {
            return Ok(());
        }
        if !pause(start, timeout) {
            bail!(
                "{} did not become ready within {}s: it booted, but \
                 PackageManager does not answer",
                name(sdk),
                timeout.as_secs()
            );
        }
    }
}
