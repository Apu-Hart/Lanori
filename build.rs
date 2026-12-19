use sevenz_rust2::encoder_options::{EncoderOptions, LZMA2Options};
use sevenz_rust2::{ArchiveEntry, EncoderConfiguration, EncoderMethod, SourceReader};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::{env, fs};

fn main() {
    println!("cargo::rerun-if-changed=Cargo.toml");
    println!("cargo::rerun-if-env-changed=TERRACOTTA_VERSION");
    println!("cargo::rerun-if-env-changed=SOURCE_DATE_EPOCH");

    let manifest_dir = PathBuf::from(get_var("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(get_var("OUT_DIR").unwrap());
    let desc = get_var("TARGET").unwrap().replace('-', "_").to_uppercase();
    let version = get_var("TERRACOTTA_VERSION").unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_owned());
    println!("cargo::rustc-env=TERRACOTTA_VERSION={}", version);

    let et_version = read_easytier_version(&manifest_dir);
    println!("cargo::rustc-env=TERRACOTTA_ET_VERSION={}", et_version);

    let target_os = get_var("CARGO_CFG_TARGET_OS").unwrap();
    if target_os != "android" {
        bundle_lanori_assets(&manifest_dir, &out_dir);
        bundle_about_art(&manifest_dir, &out_dir);
    }

    let font = manifest_dir.join("assets/fonts/LanoriSans-Regular.ttf");
    println!("cargo::rerun-if-changed={}", font.display());
    let mut source = fs::File::open(font).expect("open Lanori Sans");
    let output = fs::File::create(out_dir.join("LanoriSans-Regular.ttf.z"))
        .expect("create compressed font");
    let mut encoder = flate2::write::ZlibEncoder::new(output, flate2::Compression::best());
    std::io::copy(&mut source, &mut encoder).expect("compress Lanori Sans");
    encoder.finish().expect("finish font compression");

    let target_family = get_var("CARGO_CFG_TARGET_FAMILY").unwrap();
    if target_family == "windows" {
        println!("cargo::rerun-if-changed=build/windows/icon.ico");
        println!("cargo::rerun-if-changed=build/windows/lanori.manifest");
        let mut compiler = winresource::WindowsResource::new();
        if let Ok(windres) = get_var(&format!("CARGO_TARGET_{}_WINDRES_PATH", desc)) {
            let windres = manifest_dir.join(windres);
            compiler.set_windres_path(windres.to_str().unwrap());
        }
        if let Ok(ar) = get_var(&format!("CARGO_TARGET_{}_AR", desc)) {
            let ar = manifest_dir.join(ar);
            compiler.set_ar_path(ar.to_str().unwrap());
        }
        compiler.set("ProductName", "Lanori");
        compiler.set("InternalName", "Lanori");
        compiler.set("OriginalFilename", "Lanori.exe");
        compiler.set("FileDescription", "Lanori Native Desktop Client");
        for vs in ["FileVersion", "ProductVersion"] {
            compiler.set(vs, &version);
        }
        compiler.set_icon("build/windows/icon.ico");
        compiler.set_manifest_file("build/windows/lanori.manifest");
        compiler.compile().unwrap();
    }

    for (key, value) in env::vars() {
        if key.starts_with("CARGO_CFG_") {
            println!("cargo::rustc-env={}={}", key, value);
        }
    }
}

fn read_easytier_version(manifest_dir: &Path) -> String {
    let mut input = fs::read_to_string(manifest_dir.join("Cargo.toml"))
        .unwrap()
        .parse::<toml::Table>()
        .unwrap();
    for key in ["package", "metadata", "easytier"] {
        input = match input.into_iter().find(|(k, _)| k == key).unwrap().1 {
            toml::Value::Table(map) => map,
            _ => panic!("Expecting a table for key: {}", key),
        };
    }
    input.get("version").unwrap().as_str().unwrap().to_string()
}

fn find_first_existing(candidates: &[PathBuf], label: &str) -> PathBuf {
    for p in candidates {
        if p.is_file() {
            println!("cargo::rerun-if-changed={}", p.display());
            return p.clone();
        }
    }
    panic!(
        "Missing required embedded asset `{label}`. Checked: {:?}",
        candidates
    );
}

fn bundle_lanori_assets(manifest_dir: &Path, out_dir: &Path) {
    let project_root = manifest_dir;
    println!("cargo::rerun-if-env-changed=TERRALINK_ASSETS_DIR");
    let extra_assets = get_var("TERRALINK_ASSETS_DIR").ok().map(PathBuf::from);
    let licenses_dir = project_root.join("licenses");

    let with_extra = |base: Vec<PathBuf>, fname: &str| -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Some(ref dir) = extra_assets {
            out.push(dir.join(fname));
        }
        out.extend(base);
        out
    };

    let mut assets: Vec<(&str, &str, PathBuf)> = vec![
        (
            "runtime",
            "easytier-core.exe",
            find_first_existing(
                &with_extra(
                    vec![
                        project_root.join("candidate-bin").join("easytier-core.exe"),
                        manifest_dir.join("assets").join("easytier-core.exe"),
                    ],
                    "easytier-core.exe",
                ),
                "easytier-core.exe",
            ),
        ),
        (
            "runtime",
            "easytier-cli.exe",
            find_first_existing(
                &with_extra(
                    vec![
                        project_root.join("candidate-bin").join("easytier-cli.exe"),
                        manifest_dir.join("assets").join("easytier-cli.exe"),
                    ],
                    "easytier-cli.exe",
                ),
                "easytier-cli.exe",
            ),
        ),
        (
            "licenses",
            "LICENSE-Terracotta-AGPL.txt",
            find_first_existing(
                &with_extra(
                    vec![
                        manifest_dir.join("LICENSE"),
                        licenses_dir.join("LICENSE-Terracotta-AGPL.txt"),
                    ],
                    "LICENSE-Terracotta-AGPL.txt",
                ),
                "LICENSE-Terracotta-AGPL.txt",
            ),
        ),
        (
            "licenses",
            "LICENSE-EasyTier-LGPL.txt",
            find_first_existing(
                &with_extra(
                    vec![
                        project_root.join("easytier-candidate").join("LICENSE"),
                        licenses_dir.join("LICENSE-EasyTier-LGPL.txt"),
                    ],
                    "LICENSE-EasyTier-LGPL.txt",
                ),
                "LICENSE-EasyTier-LGPL.txt",
            ),
        ),
        (
            "licenses",
            "LICENSE-GPL-3.0.txt",
            find_first_existing(
                &with_extra(
                    vec![
                        licenses_dir.join("LICENSE-GPL-3.0.txt"),
                        manifest_dir.join("assets").join("LICENSE-GPL-3.0.txt"),
                    ],
                    "LICENSE-GPL-3.0.txt",
                ),
                "LICENSE-GPL-3.0.txt",
            ),
        ),
    ];

    for (name, path) in [
        ("OFL-LanoriSans.txt", project_root.join("assets/fonts/OFL-LanoriSans.txt")),
        ("RELEASE-LICENSES.txt", project_root.join("RELEASE-LICENSES.txt")),
    ] {
        println!("cargo::rerun-if-changed={}", path.display());
        assets.push(("licenses", name, path));
    }
    println!("cargo::rerun-if-env-changed=TERRALINK_LICENSES_ARCHIVE");
    if let Ok(path) = get_var("TERRALINK_LICENSES_ARCHIVE") {
        let archive = find_first_existing(&[PathBuf::from(path)], "licenses.zip");
        assets.push(("licenses", "licenses.zip", archive));
    }

    let (_, _, core) = assets.iter().find(|(_, name, _)| *name == "easytier-core.exe").unwrap();
    let marker = b"ET_TERRALINK_LOCAL_INGRESS_ONLY";
    let core_bytes = fs::read(core).unwrap();
    assert!(core_bytes.windows(marker.len()).any(|bytes| bytes == marker),
        "The embedded EasyTier was built without the protected room ingress guard");
    let archive_path = out_dir.join("lanori-bundle-bcj.7z");
    let manifest_path = out_dir.join("embedded_manifest.rs");
    let mut entries = Vec::new();
    let mut readers = Vec::new();
    let mut manifest_code = String::from(
        "pub struct EmbeddedAssetSpec {\n    pub category: &'static str,\n    pub name: &'static str,\n    pub archive_path: &'static str,\n    pub sha256: &'static str,\n    pub size: usize,\n}\n\npub const EMBEDDED_ASSETS: &[EmbeddedAssetSpec] = &[\n",
    );

    for (cat, name, src_path) in &assets {
        let bytes = fs::read(src_path).unwrap();
        let digest = sha256_hex(&bytes);
        let arc_name = format!("{cat}/{name}");
        manifest_code.push_str(&format!(
            "    EmbeddedAssetSpec {{ category: \"{cat}\", name: \"{name}\", archive_path: \"{arc_name}\", sha256: \"{digest}\", size: {} }},\n",
            bytes.len()
        ));
        entries.push(ArchiveEntry::new_file(&arc_name));
        readers.push(SourceReader::new(Cursor::new(bytes)));
    }
    manifest_code.push_str("];\n");

    // Skip re-compressing the 7z archive when the manifest is unchanged
    let prev_manifest = fs::read_to_string(&manifest_path).ok();
    if prev_manifest.as_deref() != Some(&manifest_code) || !archive_path.is_file() {
        let tmp_archive = out_dir.join("lanori-bundle.7z.tmp");
        let mut writer = sevenz_rust2::ArchiveWriter::new(fs::File::create(&tmp_archive).unwrap()).unwrap();
        writer.set_content_methods(vec![
            EncoderConfiguration {
                method: EncoderMethod::LZMA2,
                options: Some(EncoderOptions::LZMA2(LZMA2Options::from_level(6))),
            },
            EncoderMethod::BCJ_X86_FILTER.into(),
        ]);
        writer.push_archive_entries(entries, readers).unwrap();
        writer.finish().unwrap();
        let _ = fs::remove_file(&archive_path);
        fs::rename(&tmp_archive, &archive_path).unwrap();
        fs::write(&manifest_path, &manifest_code).unwrap();
    }

    println!("cargo::rustc-env=TERRALINK_BUNDLE_7Z={}", archive_path.display());
    println!("cargo::rustc-env=TERRALINK_MANIFEST_RS={}", manifest_path.display());
}

fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = data.to_vec();
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[i * 4], chunk[i * 4 + 1], chunk[i * 4 + 2], chunk[i * 4 + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (dst, add) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *dst = dst.wrapping_add(add);
        }
    }
    let mut out = String::with_capacity(64);
    for word in h {
        out.push_str(&format!("{word:08x}"));
    }
    out
}

pub fn get_var<K: AsRef<std::ffi::os_str::OsStr>>(key: K) -> Result<String, env::VarError> {
    println!("cargo::rerun-if-env-changed={}", key.as_ref().to_string_lossy());
    env::var(key.as_ref())
}

fn bundle_about_art(manifest_dir: &Path, out_dir: &Path) {
    let directory = manifest_dir.join("assets/about");
    println!("cargo::rerun-if-changed={}", directory.display());
    let mut files = fs::read_dir(directory)
        .expect("read About artwork directory")
        .map(|entry| entry.expect("read About artwork").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "png" || ext == "svg"))
        .collect::<Vec<_>>();
    files.sort();
    let mut art = String::from("&[");
    for file in files {
        let name = file.file_stem().and_then(|s| s.to_str()).expect("art name");
        art.push_str(&format!("({name:?}, include_bytes!({file:?}) as &'static [u8], {}),", file.extension().is_some_and(|ext| ext == "svg")));
    }
    art.push(']');
    fs::write(out_dir.join("about_art.rs"), art).expect("bundle About artwork");
}