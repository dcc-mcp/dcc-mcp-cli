fn main() {
    let manifest = "../../Cargo.toml";
    println!("cargo:rerun-if-changed={manifest}");
    let workspace: toml::Table = std::fs::read_to_string(manifest)
        .expect("workspace manifest")
        .parse()
        .expect("valid TOML");
    let tag = workspace["workspace"]["dependencies"]["dcc-mcp-client"]["tag"]
        .as_str()
        .expect("pinned Core SDK tag");
    println!(
        "cargo:rustc-env=DCC_MCP_BUNDLED_CORE_VERSION={}",
        tag.strip_prefix('v').expect("versioned Core tag")
    );
    println!(
        "cargo:rustc-env=DCC_MCP_BUILD_TARGET={}",
        std::env::var("TARGET").expect("Cargo target")
    );

    if std::env::var("CARGO_CFG_TARGET_OS").expect("Cargo target OS") == "windows" {
        embed_windows_resources();
    }
}

fn embed_windows_resources() {
    const ICON: &str = "assets/client.ico";
    println!("cargo:rerun-if-changed={ICON}");
    for (binary, description) in [
        ("dccmcp", "DCC-MCP CLI"),
        ("dcc-mcp-cli", "DCC-MCP CLI (compatibility command)"),
    ] {
        // WindowsResource derives the numeric and string versions from Cargo.
        // compile_for names the .rc/.res files and links only the matching bin.
        winresource::WindowsResource::new()
            .set_language(0x0409)
            .set_icon(ICON)
            .set("CompanyName", "DCC-MCP")
            .set("ProductName", "DCC-MCP")
            .set("FileDescription", description)
            .set("InternalName", binary)
            .set("OriginalFilename", &format!("{binary}.exe"))
            .compile_for(binary)
            .unwrap_or_else(|err| panic!("failed to embed Windows resources for {binary}: {err}"));
    }
}
