use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/jimpee.ico");
    println!("cargo:rerun-if-changed=build.rs");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let src_ico = manifest_dir.join("assets").join("jimpee.ico");
    let dst_ico = out_dir.join("jimpee.ico");
    fs::copy(&src_ico, &dst_ico).expect("failed to copy jimpee.ico into OUT_DIR");

    let rc_content = r#"1 ICON "jimpee.ico"

1 VERSIONINFO
FILEVERSION 0,1,0,0
PRODUCTVERSION 0,1,0,0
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
            VALUE "FileVersion", "0.1.0"
            VALUE "InternalName", "jimpee"
            VALUE "OriginalFilename", "jimpee.exe"
            VALUE "ProductName", "JIMPEE"
            VALUE "ProductVersion", "0.1.0"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x0409, 1200
    END
END
"#;

    let rc_path = out_dir.join("jimpee.rc");
    let obj_path = out_dir.join("jimpee_res.o");
    fs::write(&rc_path, rc_content).expect("failed to write jimpee.rc");

    let status = Command::new("windres")
        .current_dir(&out_dir)
        .args([
            "-i",
            "jimpee.rc",
            "-o",
            "jimpee_res.o",
            "--output-format=coff",
            "--target=pe-x86-64",
        ])
        .status()
        .expect("failed to invoke windres");

    assert!(status.success(), "windres failed to compile jimpee.rc");

    println!("cargo:rustc-link-arg-bin=jimpee={}", obj_path.display());
}
