fn main() {
    let ver = std::env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION");
    let out_dir = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    let src = std::fs::read_to_string("../../extension/manifest.chromium.json").expect("manifest.chromium.json");
    let stamped: String = src
        .lines()
        .map(|l| {
            if l.trim_start().starts_with("\"version\":") {
                format!("  \"version\": \"{ver}\",\n")
            } else {
                format!("{l}\n")
            }
        })
        .collect();
    std::fs::write(out_dir.join("manifest.chromium.json"), stamped).expect("write stamped manifest");

    // Bake the fixed Chromium extension ID into the binary.
    let id = std::fs::read_to_string("../../extension/EXTENSION_ID").expect("extension/EXTENSION_ID");
    println!("cargo:rustc-env=SDM_EXTENSION_ID={}", id.trim());
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");
    println!("cargo:rerun-if-changed=../../Cargo.toml");
    println!("cargo:rerun-if-changed=../../extension");
    println!("cargo:rerun-if-changed=../../packaging");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let ico = std::fs::read("../../packaging/icons/sdm.ico").expect("packaging/icons/sdm.ico");
        let res = build_win_icon_res(&ico);
        let res_path = out_dir.join("sdm.res");
        std::fs::write(&res_path, res).expect("write sdm.res");
        println!("cargo:rustc-link-arg-bins={}", res_path.display());
    }

    let cfg = slint_build::CompilerConfiguration::new().with_style("fluent".into());
    slint_build::compile_with_config("ui/app.slint", cfg).unwrap();
}

fn push_res_record(out: &mut Vec<u8>, res_type: u16, res_id: u16, mem_flags: u16, lang: u16, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize: 32 bytes for ordinal TYPE + ordinal NAME
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_type.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&mem_flags.to_le_bytes());
    out.extend_from_slice(&lang.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    while out.len() % 4 != 0 {
        out.push(0);
    }
}

/// Convert a standard `.ico` file into a Win32 `.res` resource containing `RT_ICON` + `RT_GROUP_ICON`.
fn build_win_icon_res(ico: &[u8]) -> Vec<u8> {
    assert!(ico.len() >= 6, "invalid .ico header");
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    assert!(count > 0 && ico.len() >= 6 + count * 16, "truncated .ico directory");

    let mut res = Vec::with_capacity(ico.len() + 512);
    // Standard 32-byte null header marking a 32-bit .res file.
    push_res_record(&mut res, 0, 0, 0, 0, &[]);

    let mut group = Vec::with_capacity(6 + count * 14);
    group.extend_from_slice(&ico[..6]);

    for idx in 0..count {
        let dir_off = 6 + idx * 16;
        let entry = &ico[dir_off..dir_off + 16];
        let size = u32::from_le_bytes(entry[8..12].try_into().unwrap()) as usize;
        let off = u32::from_le_bytes(entry[12..16].try_into().unwrap()) as usize;
        assert!(off + size <= ico.len(), "truncated .ico image {idx}");
        let icon_id = (idx + 1) as u16;
        push_res_record(&mut res, 3, icon_id, 0x1010, 0x0409, &ico[off..off + size]);
        group.extend_from_slice(&entry[..12]);
        group.extend_from_slice(&icon_id.to_le_bytes());
    }
    push_res_record(&mut res, 14, 1, 0x1030, 0x0409, &group);
    res
}
