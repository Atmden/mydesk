//! Embeds the icon and version information into mydesk.exe.
//!
//! Works with rc.exe (MSVC on Windows) and windres (MinGW cross-builds). When no resource
//! compiler is available (e.g. `cargo check --target x86_64-pc-windows-msvc` on Linux) the
//! exe is simply built without resources.

use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=assets/mydesk.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let icon = dir.join("assets").join("mydesk.ico");
    let icon = icon.display().to_string().replace('\\', "/");
    let v = |name: &str| std::env::var(name).unwrap_or_else(|_| "0".into());
    let (major, minor, patch) = (
        v("CARGO_PKG_VERSION_MAJOR"),
        v("CARGO_PKG_VERSION_MINOR"),
        v("CARGO_PKG_VERSION_PATCH"),
    );
    let version = v("CARGO_PKG_VERSION");
    let rc = format!(
        r#"1 ICON "{icon}"
1 VERSIONINFO
FILEVERSION {major},{minor},{patch},0
PRODUCTVERSION {major},{minor},{patch},0
FILEOS 0x40004
FILETYPE 0x1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "CompanyName", "MyDesk"
      VALUE "FileDescription", "MyDesk Remote Desktop"
      VALUE "FileVersion", "{version}"
      VALUE "InternalName", "mydesk"
      VALUE "LegalCopyright", "MyDesk contributors, GNU AGPL-3.0-or-later, https://github.com/Atmden/mydesk"
      VALUE "OriginalFilename", "mydesk.exe"
      VALUE "ProductName", "MyDesk"
      VALUE "ProductVersion", "{version}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#
    );
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("mydesk.rc");
    std::fs::write(&out, rc).expect("write mydesk.rc");
    if let Err(e) = embed_resource::compile(&out, embed_resource::NONE).manifest_optional() {
        panic!("{e}");
    }
}
