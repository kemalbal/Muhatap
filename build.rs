//! Windows: embeds the app icon (`assets/icon/muhatap.ico`, resource id 1) and version information in the
//! executable, so Explorer, the taskbar and Task Manager show "Muhatap" with its icon.

use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/icon/muhatap.ico");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let root = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let icon = root.join("assets").join("icon").join("muhatap.ico");
    let version = env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION");
    let mut parts = version.split(['.', '-', '+']).map(|p| p.parse::<u16>().unwrap_or(0));
    let (major, minor, patch) = (parts.next().unwrap_or(0), parts.next().unwrap_or(0), parts.next().unwrap_or(0));

    // Numeric constants instead of <winver.h>, so the file compiles with both windres and rc.exe:
    // FILEOS 0x40004 = VOS_NT_WINDOWS32, FILETYPE 0x1 = VFT_APP. The file is UTF-8 (the copyright sign); the pragma
    // tells both compilers so. CompanyName and LegalCopyright name the publisher in Explorer's file properties, which
    // is all an unsigned exe can show.
    let rc = format!(
        r#"#pragma code_page(65001)
1 ICON "{icon}"

1 VERSIONINFO
FILEVERSION {major},{minor},{patch},0
PRODUCTVERSION {major},{minor},{patch},0
FILEFLAGSMASK 0x3f
FILEFLAGS 0x0
FILEOS 0x40004
FILETYPE 0x1
FILESUBTYPE 0x0
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904b0"
    BEGIN
      VALUE "CompanyName", "Muhatap contributors"
      VALUE "FileDescription", "Muhatap"
      VALUE "FileVersion", "{version}"
      VALUE "InternalName", "muhatap"
      VALUE "LegalCopyright", "© 2026 Muhatap contributors. GPL-3.0-or-later"
      VALUE "OriginalFilename", "muhatap.exe"
      VALUE "ProductName", "Muhatap"
      VALUE "ProductVersion", "{version}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#,
        icon = icon.display().to_string().replace('\\', "/"),
    );
    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR")).join("muhatap.rc");
    std::fs::write(&out, rc).expect("writing muhatap.rc");
    embed_resource::compile(&out, embed_resource::NONE).manifest_optional().expect("embedding the icon resource");
}
