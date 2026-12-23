//! Flash a GSI, the optional GKI kernel, or restore stock from a backup.

use crate::backup::{self, BackupManifest};
use crate::consts::{self, Variant};
use crate::download;
use crate::proc;
use crate::report::Reporter;
use crate::{device, Result, Settings};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

fn parse_size(value: &str) -> Option<u64> {
    let v = value.trim();
    let v = v.strip_prefix("0x").unwrap_or(v);
    u64::from_str_radix(v, 16).ok()
}

fn backup_slot(backup_dir: &Path, manifest: &BackupManifest) -> Result<String> {
    backup::backup_slot(backup_dir, manifest)
}

fn system_name(slot: &str) -> String {
    format!("system_{slot}")
}

/// Flash a raw ext4 GSI. The vbmeta patch runs in LK fastboot with the replug
/// prompt; the system write runs in fastbootd.
pub fn flash(
    rep: &dyn Reporter,
    settings: &Settings,
    backup_dir: &Path,
    image: Option<&Path>,
    variant: Variant,
    force: bool,
    dry_run: bool,
) -> Result<()> {
    let manifest = backup::load_backup(backup_dir)?;
    backup::verify_backup(rep, backup_dir, &manifest)?;
    let slot = backup_slot(backup_dir, &manifest)?;
    let system = system_name(&slot);
    let product = format!("product_{slot}");
    let vbmeta_name = format!("vbmeta_{slot}");
    let vbmeta = backup_dir.join(format!("{vbmeta_name}.img"));
    if !vbmeta.exists() {
        anyhow::bail!("backup is missing {vbmeta_name}.img");
    }

    let (image, label) = match image {
        Some(path) => (
            download::ensure_custom_image(rep, path)?,
            "Custom GSI".to_string(),
        ),
        None => (
            download::ensure_lineage(rep, settings, variant)?,
            variant.label().to_string(),
        ),
    };
    let image_size = fs::metadata(&image)?.len();
    rep.log(&format!(
        "{label}: {} ({image_size} bytes)",
        image.display()
    ));

    if dry_run {
        rep.log("dry run; would run:");
        rep.log("  adb reboot fastboot");
        rep.log(&format!("  fastboot delete-logical-partition {product}"));
        rep.log(&format!(
            "  fastboot resize-logical-partition {system} <size>   # if needed"
        ));
        rep.log(&format!("  fastboot flash {system} {}", image.display()));
        rep.log("  fastboot reboot bootloader");
        rep.log("  unplug -> Enter -> plug, then:");
        rep.log(&format!(
            "  fastboot --disable-verity --disable-verification flash {vbmeta_name} {}",
            vbmeta.display()
        ));
        rep.log("  fastboot reboot recovery, then Factory data reset");
        return Ok(());
    }

    let summary = device::require_model(rep)?;
    if summary.locked != "0" {
        anyhow::bail!("bootloader is locked; unlock first");
    }
    let device_slot = summary.slot.trim_start_matches('_');
    if !device_slot.is_empty() && device_slot != slot {
        anyhow::bail!(
            "backup is slot {slot} but the device is slot {device_slot}; make a matching backup"
        );
    }
    if !summary.lineage.is_empty() && !force {
        anyhow::bail!("a LineageOS/GSI system is already running; pass --force to replace it");
    }

    device::ensure_adb(rep)?;
    proc::adb_ok(rep, &["reboot", "fastboot"])?;
    device::wait_for_fastboot(rep, 180)?;
    if device::fastboot_getvar(rep, "is-userspace")?.to_lowercase() != "yes" {
        anyhow::bail!("not in fastbootd (is-userspace != yes); run `adb reboot fastboot` again");
    }

    let product_size = parse_size(&device::fastboot_getvar(
        rep,
        &format!("partition-size:{product}"),
    )?)
    .unwrap_or(0);
    if product_size > 0 {
        rep.log(&format!("deleting {product} to free super space"));
        let _ = proc::fastboot_ok(rep, &["delete-logical-partition", &product]);
    }

    let current = parse_size(&device::fastboot_getvar(
        rep,
        &format!("partition-size:{system}"),
    )?)
    .unwrap_or(0);
    rep.log(&format!("{system} size: {current} bytes"));
    if current < image_size {
        let target = std::cmp::max(image_size + 64 * 1024 * 1024, 3_000_000_000);
        rep.log(&format!("resizing {system} to {target} bytes"));
        proc::fastboot_ok(
            rep,
            &["resize-logical-partition", &system, &target.to_string()],
        )?;
        let now = parse_size(&device::fastboot_getvar(
            rep,
            &format!("partition-size:{system}"),
        )?)
        .unwrap_or(0);
        if now < image_size {
            anyhow::bail!("{system} is still too small ({now} < {image_size})");
        }
    }

    let image_path = image
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-UTF8 image path"))?;
    rep.log(&format!("flashing {system}"));
    proc::fastboot_ok(rep, &["flash", &system, image_path])?;

    rep.log("rebooting to bootloader to patch vbmeta");
    proc::fastboot_ok(rep, &["reboot", "bootloader"])?;
    device::wait_for_fastboot(rep, 180)?;
    device::replug_prompt(rep);
    rep.log("starting vbmeta flash; plug the tablet in when it is waiting");
    let vbmeta_path = vbmeta
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-UTF8 vbmeta path"))?;
    proc::fastboot_ok(
        rep,
        &[
            "--disable-verity",
            "--disable-verification",
            "flash",
            &vbmeta_name,
            vbmeta_path,
        ],
    )?;

    rep.log("");
    rep.log("On the tablet: Recovery -> Wipe data/factory reset -> Factory data reset.");
    proc::fastboot_ok(rep, &["reboot", "recovery"])?;
    device::wait_for_adb(rep, 3600, true)?;
    let now = device::summary(rep)?;
    if !now.lineage.is_empty() {
        rep.log(&format!("LineageOS booted: {}", now.lineage));
    } else {
        rep.log(&format!(
            "GSI booted: fingerprint={:?} slot={}",
            now.fingerprint, now.slot
        ));
    }
    rep.log("Check touch, rotation, speakers, cameras, Bluetooth, charging and sleep.");
    Ok(())
}

/// Flash the Google GKI boot image to the active slot. Stock vendor modules
/// and the stock vendor_boot remain in place.
pub fn flash_gki(
    rep: &dyn Reporter,
    settings: &Settings,
    image: Option<&Path>,
    dry_run: bool,
) -> Result<()> {
    if dry_run {
        let slot = "b";
        rep.log(&format!(
            "dry run; would flash {} to boot_{slot} and reboot",
            image
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "the released GKI image".to_string())
        ));
        return Ok(());
    }

    let summary = device::require_model(rep)?;
    let slot = summary.slot.trim_start_matches('_').to_string();
    if slot != "a" && slot != "b" {
        anyhow::bail!("cannot determine the active slot");
    }
    if summary.locked != "0" {
        anyhow::bail!("bootloader is locked; unlock first");
    }

    let image = match image {
        Some(path) => path
            .canonicalize()
            .map_err(|e| anyhow::anyhow!("cannot open {}: {e}", path.display()))?,
        None => download::ensure_gki(rep, settings)?,
    };
    let image_str = image
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-UTF8 image path"))?;

    device::ensure_adb(rep)?;
    proc::adb_ok(rep, &["reboot", "bootloader"])?;
    device::wait_for_fastboot(rep, 180)?;
    device::replug_prompt(rep);
    rep.log("starting GKI boot flash; plug the tablet in when it is waiting");
    proc::fastboot_ok(rep, &["flash", &format!("boot_{slot}"), image_str])?;
    proc::fastboot_ok(rep, &["reboot"])?;
    rep.log("GKI kernel flashed. Revert with the stock boot image from your backup.");
    Ok(())
}

fn variant_from_props(version: &str, release_type: &str, ota_url: &str) -> Option<Variant> {
    let version = version.to_ascii_lowercase();
    let release_type = release_type.to_ascii_lowercase();
    let ota_url = ota_url.to_ascii_lowercase();
    if version.contains("gapps") || release_type.contains("gapps") {
        Some(Variant::Gapps)
    } else if version.contains("vanilla") || release_type.contains("vanilla") {
        Some(Variant::Vanilla)
    } else if ota_url.contains("microg") || release_type.contains("microg") {
        Some(Variant::MicroG)
    } else {
        None
    }
}

fn detect_variant(rep: &dyn Reporter) -> Result<Option<Variant>> {
    let props = device::getprops(rep)?;
    let get = |key: &str| props.get(key).map(String::as_str).unwrap_or("");
    if let Some(variant) = variant_from_props(
        get("ro.lineage.version"),
        get("ro.lineage.releasetype"),
        get("ro.system.ota.json_url"),
    ) {
        return Ok(Some(variant));
    }
    let out = proc::adb(
        rep,
        &[
            "shell",
            "if [ -d /system/product/priv-app/FakeStore ]; then echo microg; elif [ -d /system/product/priv-app/Phonesky ]; then echo gapps; else echo vanilla; fi",
        ],
    )?;
    Ok(match out.trim() {
        "microg" => Some(Variant::MicroG),
        "gapps" => Some(Variant::Gapps),
        "vanilla" => Some(Variant::Vanilla),
        _ => None,
    })
}

/// Update an installed LineageOS GSI in place, preserving userdata.
///
/// The patched DTBO is flashed in LK fastboot and the system image is flashed
/// in fastbootd. Boot, vbmeta, init_boot, and userdata are left untouched.
pub fn update(
    rep: &dyn Reporter,
    settings: &Settings,
    requested_variant: Option<Variant>,
    yes: bool,
    dry_run: bool,
) -> Result<()> {
    let mode = device::adb_mode();
    if mode != device::AdbMode::Android {
        anyhow::bail!(
            "update needs the tablet booted in Android with USB debugging enabled (adb mode: {mode:?})"
        );
    }
    let summary = device::require_model(rep)?;
    if summary.locked != "0" {
        anyhow::bail!("bootloader is locked; unlock first");
    }
    if summary.lineage.is_empty() {
        anyhow::bail!("no LineageOS installation detected; use the wizard for a fresh install");
    }
    let slot = summary.slot.trim_start_matches('_').to_string();
    if slot != "a" && slot != "b" {
        anyhow::bail!("cannot determine active slot from ro.boot.slot_suffix={:?}", summary.slot);
    }
    let detected = detect_variant(rep)?;
    let variant = match (requested_variant, detected) {
        (Some(requested), Some(found)) if requested != found => {
            anyhow::bail!(
                "running variant is {} but --variant {} was requested; update keeps the installed variant (use the wizard to switch variants)",
                found.label(),
                requested.label()
            );
        }
        (Some(requested), _) => requested,
        (None, Some(found)) => found,
        (None, None) => anyhow::bail!(
            "could not detect the installed variant; pass --variant vanilla, microg, or gapps"
        ),
    };

    let spec = variant.spec();
    let system = format!("system_{slot}");
    let dtbo_name = format!("dtbo_{slot}");
    let image_size = spec.img_size;

    rep.log("");
    rep.log("Update plan");
    rep.log(&format!("  variant: {}", variant.label()));
    rep.log(&format!("  active slot: {slot}"));
    rep.log("  userdata: preserved (no wipe, no factory reset)");
    rep.log("  boot/vbmeta/init_boot: unchanged");
    rep.log(&format!("  GSI asset: {}", spec.asset.file_name));
    rep.log(&format!(
        "  DTBO: patched {dtbo_name}.img from {}",
        consts::STOCK_SMALL.file_name
    ));
    rep.log("");

    if dry_run {
        rep.log("dry run; would run:");
        rep.log(&format!("  download and verify {}", spec.asset.url));
        rep.log(&format!(
            "  download and verify {} (extract patched DTBO)",
            consts::STOCK_SMALL.url
        ));
        rep.log("  adb reboot bootloader");
        rep.log(&format!("  fastboot flash {dtbo_name} <extracted {dtbo_name}.img>"));
        rep.log("  fastboot reboot fastboot");
        rep.log(&format!("  fastboot flash {system} <extracted {}>", spec.img_name));
        rep.log("  fastboot reboot");
        rep.log("  (userdata is not wiped and Recovery factory reset is not used)");
        return Ok(());
    }

    if !yes {
        print!("Type UPDATE to continue: ");
        let _ = io::stdout().flush();
        let mut line = String::new();
        io::stdin().read_line(&mut line)?;
        if line.trim() != "UPDATE" {
            anyhow::bail!("update not confirmed; nothing changed");
        }
    }

    let image = download::ensure_lineage(rep, settings, variant)?;
    let actual_size = fs::metadata(&image)?.len();
    if actual_size != image_size && image_size != 0 {
        anyhow::bail!(
            "{} has unexpected size {actual_size} (expected {image_size})",
            image.display()
        );
    }
    let stock = download::ensure_stock(rep, settings)?;
    let dtbo = stock.join(format!("{dtbo_name}.img"));
    if !dtbo.exists() {
        anyhow::bail!("stock bundle is missing {dtbo_name}.img");
    }

    rep.log("rebooting to LK fastboot to flash patched DTBO");
    proc::adb_ok(rep, &["reboot", "bootloader"])?;
    device::wait_for_fastboot(rep, 180)?;

    rep.log(&format!("flashing patched {dtbo_name}"));
    let dtbo_str = dtbo
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-UTF8 dtbo path"))?;
    proc::fastboot_ok(rep, &["flash", &dtbo_name, dtbo_str])?;

    rep.log("rebooting to fastbootd to flash the system image");
    proc::fastboot_ok(rep, &["reboot", "fastboot"])?;
    device::wait_for_fastbootd(rep, 240)?;

    let current = device::fastboot_getvar(rep, "current-slot")?;
    if !current.is_empty() && current.trim().trim_start_matches('_') != slot {
        anyhow::bail!("fastbootd is on slot {current:?}, expected {slot}");
    }
    let unlocked = device::fastboot_getvar(rep, "unlocked")?;
    if !unlocked.is_empty() && !unlocked.to_lowercase().contains("yes") {
        anyhow::bail!("bootloader reports unlocked={unlocked:?}");
    }

    let product = format!("product_{slot}");
    let current_size = parse_size(&device::fastboot_getvar(
        rep,
        &format!("partition-size:{system}"),
    )?)
    .unwrap_or(0);
    rep.log(&format!("{system} size: {current_size} bytes, image: {actual_size} bytes"));
    if current_size < actual_size {
        let product_size = parse_size(&device::fastboot_getvar(
            rep,
            &format!("partition-size:{product}"),
        )?)
        .unwrap_or(0);
        if product_size > 0 {
            rep.log(&format!("deleting {product} to free super space"));
            let _ = proc::fastboot_ok(rep, &["delete-logical-partition", &product]);
        }
        let target = std::cmp::max(actual_size + 64 * 1024 * 1024, 3_000_000_000);
        rep.log(&format!("resizing {system} to {target} bytes"));
        proc::fastboot_ok(
            rep,
            &["resize-logical-partition", &system, &target.to_string()],
        )?;
        let now = parse_size(&device::fastboot_getvar(
            rep,
            &format!("partition-size:{system}"),
        )?)
        .unwrap_or(0);
        if now < actual_size {
            anyhow::bail!("{system} is still too small ({now} < {actual_size})");
        }
    }

    rep.log(&format!("flashing {system} (userdata preserved)"));
    let image_str = image
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-UTF8 image path"))?;
    proc::fastboot_ok(rep, &["flash", &system, image_str])?;

    rep.log("rebooting to Android");
    proc::fastboot_ok(rep, &["reboot"])?;
    device::wait_for_adb(rep, 900, true)?;
    let now = device::require_model(rep)?;
    rep.log("");
    rep.log("Update complete (userdata preserved)");
    rep.log(&format!("  slot: {}", now.slot));
    rep.log(&format!(
        "  lineage: {}",
        if now.lineage.is_empty() {
            "GSI"
        } else {
            &now.lineage
        }
    ));
    if let Ok(uname) = proc::adb(rep, &["shell", "uname", "-r"]) {
        rep.log(&format!("  kernel: {}", uname.trim()));
    }
    rep.log("Do not run Factory data reset; your data was kept.");
    Ok(())
}

fn run_lpunpack(super_img: &Path, outdir: &Path, slot: &str) -> Result<Vec<(String, PathBuf)>> {
    fs::create_dir_all(outdir)?;
    let parts = [
        "system",
        "product",
        "vendor",
        "system_ext",
        "vendor_dlkm",
        "system_dlkm",
        "odm_dlkm",
    ];
    let mut args = vec![format!("--slot={}", consts::slot_number(slot))];
    for part in parts {
        args.push("-p".to_string());
        args.push(format!("{part}_{slot}"));
    }
    args.push(super_img.display().to_string());
    args.push(outdir.display().to_string());
    let status = Command::new("lpunpack")
        .args(&args)
        .status()
        .map_err(|e| anyhow::anyhow!("cannot run lpunpack: {e}"))?;
    if !status.success() {
        anyhow::bail!("lpunpack failed; install it or use the full super restore");
    }
    let mut out = Vec::new();
    for part in parts {
        let name = format!("{part}_{slot}");
        let path = outdir.join(format!("{name}.img"));
        if !path.exists() {
            anyhow::bail!("lpunpack did not produce {name}.img");
        }
        out.push((name, path));
    }
    Ok(out)
}

fn restore_logical(
    rep: &dyn Reporter,
    settings: &Settings,
    backup_dir: &Path,
    slot: &str,
) -> Result<()> {
    let super_img = backup_dir.join("super.img");
    if !super_img.exists() {
        anyhow::bail!("backup has no super.img; cannot use --logical");
    }
    let outdir = settings.workdir.join("restore-logical");
    let parts = run_lpunpack(&super_img, &outdir, slot)?;

    proc::fastboot_ok(rep, &["reboot", "fastboot"])?;
    device::wait_for_fastboot(rep, 180)?;
    if device::fastboot_getvar(rep, "is-userspace")?.to_lowercase() != "yes" {
        anyhow::bail!("could not enter fastbootd for the logical restore");
    }

    for (name, path) in parts {
        let size = fs::metadata(&path)?.len();
        rep.log(&format!("restoring {name} ({size} bytes)"));
        let _ = proc::fastboot_ok(rep, &["delete-logical-partition", &name]);
        proc::fastboot_ok(rep, &["create-logical-partition", &name, &size.to_string()])?;
        proc::fastboot_ok(rep, &["flash", &name, &path.display().to_string()])?;
    }
    Ok(())
}

/// Restore stock boot/vbmeta/super from a backup.
pub fn restore(
    rep: &dyn Reporter,
    settings: &Settings,
    backup_dir: &Path,
    no_super: bool,
    logical: bool,
    dry_run: bool,
) -> Result<()> {
    let manifest = backup::load_backup(backup_dir)?;
    backup::verify_backup(rep, backup_dir, &manifest)?;
    let slot = backup_slot(backup_dir, &manifest)?;
    let physicals = consts::restore_physical(&slot);

    if dry_run {
        rep.log("dry run; would run (LK fastboot):");
        for name in &physicals {
            rep.log(&format!(
                "  fastboot flash {name} {}/{name}.img",
                backup_dir.display()
            ));
        }
        if logical {
            rep.log("  fastboot reboot fastboot");
            rep.log("  extract logical partitions with lpunpack, then flash them in fastbootd");
        } else if !no_super {
            rep.log(&format!(
                "  fastboot flash super {}/super.img",
                backup_dir.display()
            ));
        }
        rep.log("  fastboot reboot recovery, then Factory data reset");
        return Ok(());
    }

    device::ensure_fastboot(rep)?;
    device::replug_prompt(rep);

    for (i, name) in physicals.iter().enumerate() {
        let path = backup_dir.join(format!("{name}.img"));
        if !path.exists() {
            anyhow::bail!("backup is missing {}", path.display());
        }
        if i == 0 {
            rep.log("starting the first stock flash; plug the tablet in when it is waiting");
        }
        proc::fastboot_ok(rep, &["flash", name, &path.display().to_string()])?;
    }

    if logical {
        restore_logical(rep, settings, backup_dir, &slot)?;
    } else if !no_super {
        let super_img = backup_dir.join("super.img");
        if !super_img.exists() {
            anyhow::bail!("backup is missing {}", super_img.display());
        }
        if let Err(err) =
            proc::fastboot_ok(rep, &["flash", "super", &super_img.display().to_string()])
        {
            anyhow::bail!(
                "super restore failed: {err}\nRerun with --logical (Linux, needs lpunpack) or use the manual recovery guide."
            );
        }
    }

    rep.log("");
    rep.log("On the tablet: Recovery -> Wipe data/factory reset -> Factory data reset.");
    proc::fastboot_ok(rep, &["reboot", "recovery"])?;
    Ok(())
}

/// Fastbootd-only install for the wizard. The stock physical images come from
/// the small stock bundle; the stock vendor modules stay in place.
pub fn install_fastbootd(
    rep: &dyn Reporter,
    settings: &Settings,
    slot: &str,
    variant: Variant,
    stock_vbmeta: &Path,
    stock_boot: &Path,
    stock_init_boot: &Path,
    stock_dtbo: &Path,
    use_gki: bool,
    dry_run: bool,
) -> Result<()> {
    let image = download::ensure_lineage(rep, settings, variant)?;
    let gki = if use_gki {
        Some(download::ensure_gki(rep, settings)?)
    } else {
        None
    };
    let image_size = fs::metadata(&image)?.len();
    if !stock_vbmeta.exists() {
        anyhow::bail!("missing stock vbmeta {}", stock_vbmeta.display());
    }
    if !stock_init_boot.exists() {
        anyhow::bail!("missing stock init_boot {}", stock_init_boot.display());
    }
    if !stock_dtbo.exists() {
        anyhow::bail!("missing stock dtbo {}", stock_dtbo.display());
    }
    if gki.is_none() && !stock_boot.exists() {
        anyhow::bail!("missing stock boot {}", stock_boot.display());
    }

    let system = format!("system_{slot}");
    let product = format!("product_{slot}");
    let vbmeta_name = format!("vbmeta_{slot}");
    let boot_name = format!("boot_{slot}");
    let init_boot_name = format!("init_boot_{slot}");
    let dtbo_name = format!("dtbo_{slot}");
    let boot_image = match &gki {
        Some(gki) => gki.clone(),
        None => stock_boot.to_path_buf(),
    };

    if dry_run {
        rep.log("dry run; would run:");
        rep.log("LK fastboot (physical images):");
        rep.log("  adb reboot bootloader   # or fastboot reboot bootloader from fastbootd");
        rep.log("  unplug, Enter, first flash starts; plug when it is waiting");
        rep.log(&format!(
            "  fastboot flash {boot_name} {}",
            boot_image.display()
        ));
        rep.log(&format!(
            "  fastboot --disable-verity --disable-verification flash {vbmeta_name} {}",
            stock_vbmeta.display()
        ));
        rep.log(&format!(
            "  fastboot flash {init_boot_name} {}",
            stock_init_boot.display()
        ));
        rep.log(&format!(
            "  fastboot flash {dtbo_name} {}",
            stock_dtbo.display()
        ));
        rep.log("  fastboot reboot fastboot");
        rep.log("fastbootd (system image):");
        rep.log(&format!("  fastboot delete-logical-partition {product}"));
        rep.log(&format!(
            "  fastboot resize-logical-partition {system} <size>"
        ));
        rep.log(&format!("  fastboot flash {system} {}", image.display()));
        rep.log("  fastboot -w");
        rep.log("  fastboot reboot recovery, then choose Factory data reset (not Try again)");
        return Ok(());
    }

    let in_fastbootd = device::fastboot_serial().is_some()
        && !crate::unlock::lk_present()
        && device::fastboot_getvar(rep, "is-userspace")?.eq_ignore_ascii_case("yes");
    if in_fastbootd {
        rep.log("rebooting from fastbootd to LK fastboot for the physical images");
        proc::fastboot_ok(rep, &["reboot", "bootloader"])?;
    } else if device::fastboot_serial().is_some() && crate::unlock::lk_present() {
        rep.log("already in LK fastboot");
    } else if device::adb_present() {
        rep.log("rebooting to LK fastboot for the physical images");
        proc::adb_ok(rep, &["reboot", "bootloader"])?;
    } else {
        anyhow::bail!("need recovery adb, Android adb, fastbootd, or LK fastboot");
    }

    rep.log("starting the first LK flash; the command waits for the tablet");
    let boot_str = boot_image
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-UTF8 boot image path"))?;
    proc::fastboot_ok(rep, &["flash", &boot_name, boot_str])?;

    rep.log("flashing stock vbmeta with verity disabled");
    let vbmeta_str = stock_vbmeta
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-UTF8 vbmeta path"))?;
    proc::fastboot_ok(
        rep,
        &[
            "--disable-verity",
            "--disable-verification",
            "flash",
            &vbmeta_name,
            vbmeta_str,
        ],
    )?;

    rep.log("flashing stock init_boot");
    let init_str = stock_init_boot
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-UTF8 init_boot path"))?;
    proc::fastboot_ok(rep, &["flash", &init_boot_name, init_str])?;

    rep.log("flashing stock dtbo");
    let dtbo_str = stock_dtbo
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("non-UTF8 dtbo path"))?;
    proc::fastboot_ok(rep, &["flash", &dtbo_name, dtbo_str])?;

    rep.log("physical images done; entering fastbootd for the system image");
    proc::fastboot_ok(rep, &["reboot", "fastboot"])?;
    device::wait_for_fastbootd(rep, 240)?;

    let current = device::fastboot_getvar(rep, "current-slot")?;
    if !current.is_empty() && current.trim().trim_start_matches('_') != slot {
        anyhow::bail!("fastbootd is on slot {current:?}, expected {slot}");
    }
    let unlocked = device::fastboot_getvar(rep, "unlocked")?;
    if !unlocked.is_empty() && !unlocked.to_lowercase().contains("yes") {
        anyhow::bail!("bootloader reports unlocked={unlocked:?}");
    }

    let product_size = parse_size(&device::fastboot_getvar(
        rep,
        &format!("partition-size:{product}"),
    )?)
    .unwrap_or(0);
    if product_size > 0 {
        rep.log(&format!("deleting {product} to free super space"));
        let _ = proc::fastboot_ok(rep, &["delete-logical-partition", &product]);
    }

    let current_size = parse_size(&device::fastboot_getvar(
        rep,
        &format!("partition-size:{system}"),
    )?)
    .unwrap_or(0);
    if current_size < image_size {
        let target = std::cmp::max(image_size + 64 * 1024 * 1024, 3_000_000_000);
        rep.log(&format!("resizing {system} to {target} bytes"));
        proc::fastboot_ok(
            rep,
            &["resize-logical-partition", &system, &target.to_string()],
        )?;
    }

    rep.log(&format!("flashing {system}"));
    proc::fastboot_ok(rep, &["flash", &system, &image.display().to_string()])?;

    rep.log("wiping userdata and metadata");
    proc::fastboot_ok(rep, &["-w"])?;
    rep.log("rebooting to recovery for the final factory reset");
    rep.log("On the tablet choose Factory data reset, not Try again, then confirm.");
    let _ = proc::fastboot_ok(rep, &["reboot", "recovery"]);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_variant_from_lineage_props() {
        assert_eq!(
            variant_from_props("23.2-20260524-VANILLA-EXT4-GSI", "VANILLA", ""),
            Some(Variant::Vanilla)
        );
        assert_eq!(
            variant_from_props("23.2-20260524-GAPPS-EXT4-GSI", "GAPPS", ""),
            Some(Variant::Gapps)
        );
        assert_eq!(
            variant_from_props(
                "23.2-20261118-UNOFFICIAL-GSI",
                "UNOFFICIAL",
                "https://sourceforge.net/projects/lineageos-4-microg/files/GSI/16/ota.json/download"
            ),
            Some(Variant::MicroG)
        );
        assert_eq!(variant_from_props("", "", ""), None);
    }
}
