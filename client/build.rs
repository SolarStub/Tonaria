// Embeds the Tonaria application icon, version info, and PerMonitorV2 DPI
// awareness manifest into the Windows executable.
fn main() {
    println!("cargo:rerun-if-changed=assets/tonaria.ico");
    let version = env!("CARGO_PKG_VERSION");
    // Windows SxS `<assemblyIdentity version="...">` requires strictly numeric
    // `major.minor.patch.build`; strip any `-prerelease` or `+build` suffix.
    let numeric_version = version.split(['-', '+']).next().unwrap_or("0.1.0");
    let manifest = MANIFEST_TEMPLATE.replace("{{VERSION}}", numeric_version);
    let mut res = winres::WindowsResource::new();
    res.set_icon("assets/tonaria.ico");
    res.set("ProductName", "Tonaria");
    res.set("CompanyName", "SolarStub");
    res.set("FileDescription", "Tonaria — quiet desktop presence");
    res.set(
        "LegalCopyright",
        "Copyright (c) 2026 SolarStub (potato2236)",
    );
    res.set_manifest(&manifest);
    if let Err(err) = res.compile() {
        eprintln!("winres: {err}");
        std::process::exit(1);
    }
}

const MANIFEST_TEMPLATE: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity version="{{VERSION}}.0" name="Tonaria" type="win32"/>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
      <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
    </windowsSettings>
  </application>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <!-- Windows 10 and 11 -->
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
</assembly>
"#;
