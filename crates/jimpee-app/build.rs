use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn parse_version_quad(version: &str) -> (u16, u16, u16, u16) {
    let base = version.split(['-', '+']).next().unwrap_or("0.0.0");
    let mut parts = base.split('.');
    let major = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let minor = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let patch = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let build = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    (major, minor, patch, build)
}

fn find_msvc_rc() -> Option<PathBuf> {
    if Command::new("rc.exe").arg("/?").output().is_ok() {
        return Some(PathBuf::from("rc.exe"));
    }

    let kits_bin = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let entries = fs::read_dir(kits_bin).ok()?;
    let mut versions: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    versions.sort();
    for ver_dir in versions.into_iter().rev() {
        let candidate = ver_dir.join("x64").join("rc.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn compile_with_rc(rc_exe: &Path, work_dir: &Path, out_res: &Path) -> bool {
    Command::new(rc_exe)
        .current_dir(work_dir)
        .args(["/nologo", "/fo"])
        .arg(out_res)
        .arg("jimpee.rc")
        .status()
        .is_ok_and(|s| s.success())
}

fn compile_with_windres(work_dir: &Path, out_obj: &Path) -> bool {
    for bin in ["windres", "x86_64-w64-mingw32-windres"] {
        let ok = Command::new(bin)
            .current_dir(work_dir)
            .args([
                "-i",
                "jimpee.rc",
                "-o",
                "jimpee_res.o",
                "--output-format=coff",
                "--target=pe-x86-64",
            ])
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            let produced = work_dir.join("jimpee_res.o");
            if produced == out_obj {
                return true;
            }
            if fs::copy(&produced, out_obj).is_ok() {
                return true;
            }
        }
    }
    false
}

fn main() {
    println!("cargo:rerun-if-changed=assets/jimpee.ico");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let pkg_version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_string());
    let (maj, min, pat, bld) = parse_version_quad(&pkg_version);
    let safe_ver_str = pkg_version.replace(['"', '\\', '\r', '\n'], "");

    let src_ico = manifest_dir.join("assets").join("jimpee.ico");

    // Stage in a spaceless temp directory if OUT_DIR contains spaces so GNU windres never splits paths.
    let needs_temp_stage = out_dir.to_string_lossy().contains(' ');
    let stage_dir = if needs_temp_stage {
        let dir = env::temp_dir().join(format!("jimpee_rc_{}", std::process::id()));
        if fs::create_dir_all(&dir).is_ok() {
            dir
        } else {
            out_dir.clone()
        }
    } else {
        out_dir.clone()
    };

    let dst_ico = stage_dir.join("jimpee.ico");
    if let Err(e) = fs::copy(&src_ico, &dst_ico) {
        println!("cargo:warning=Could not copy jimpee.ico for Windows resource embedding: {e}");
        return;
    }

    let rc_content = format!(
        r#"1 ICON "jimpee.ico"

1 VERSIONINFO
FILEVERSION {maj},{min},{pat},{bld}
PRODUCTVERSION {maj},{min},{pat},{bld}
FILEFLAGSMASK 0x3fL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904b0"
        BEGIN
            VALUE "CompanyName", "JIMPEE Open-Source Audio"
            VALUE "FileDescription", "JIMPEE Audio Mixer"
            VALUE "FileVersion", "{safe_ver_str}"
            VALUE "InternalName", "jimpee"
            VALUE "OriginalFilename", "jimpee.exe"
            VALUE "ProductName", "JIMPEE"
            VALUE "ProductVersion", "{safe_ver_str}"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x0409, 1200
    END
END
"#
    );

    let rc_path = stage_dir.join("jimpee.rc");
    if let Err(e) = fs::write(&rc_path, rc_content) {
        println!("cargo:warning=Could not write jimpee.rc: {e}");
        return;
    }

    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let linked_resource = if target_env == "msvc" {
        let res_path = out_dir.join("jimpee_res.res");
        if let Some(rc_exe) = find_msvc_rc() {
            if compile_with_rc(&rc_exe, &stage_dir, &res_path) {
                Some(res_path)
            } else {
                None
            }
        } else {
            let obj_path = out_dir.join("jimpee_res.o");
            if compile_with_windres(&stage_dir, &obj_path) {
                Some(obj_path)
            } else {
                None
            }
        }
    } else {
        let obj_path = out_dir.join("jimpee_res.o");
        if compile_with_windres(&stage_dir, &obj_path) {
            Some(obj_path)
        } else if let Some(rc_exe) = find_msvc_rc() {
            let res_path = out_dir.join("jimpee_res.res");
            if compile_with_rc(&rc_exe, &stage_dir, &res_path) {
                Some(res_path)
            } else {
                None
            }
        } else {
            None
        }
    };

    if needs_temp_stage && stage_dir != out_dir {
        let _ = fs::remove_dir_all(&stage_dir);
    }

    if let Some(res_file) = linked_resource {
        println!("cargo:rustc-link-arg-bin=jimpee={}", res_file.display());
    } else {
        println!(
            "cargo:warning=Neither rc.exe nor windres was found; jimpee.exe will be built without embedded icon/version resources."
        );
    }
}
