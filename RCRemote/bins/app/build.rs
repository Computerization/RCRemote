//! 在 ASCII 临时目录中编译图标和清单，兼容 Windows 资源编译器使用系统代码页读取路径的行为。

use std::path::PathBuf;
use std::process::Command;

fn find_sdk_tool(name: &str) -> Option<PathBuf> {
    let roots = [
        r"C:\Program Files (x86)\Windows Kits\10\bin",
        r"C:\Program Files\Windows Kits\10\bin",
    ];
    for root in roots {
        let Ok(ver_dirs) = std::fs::read_dir(root) else {
            continue;
        };
        let mut candidates: Vec<PathBuf> = ver_dirs
            .filter_map(|e| e.ok())
            .map(|e| e.path().join("x64").join(name))
            .filter(|p| p.exists())
            .collect();
        // 版本号大的排后面，pop 取最新 SDK
        candidates.sort();
        if let Some(p) = candidates.pop() {
            return Some(p);
        }
    }
    None
}

/// 一个纯 ASCII 的工作目录（优先 %TEMP%，带中文用户名时退回系统盘）
fn ascii_temp_dir() -> PathBuf {
    let base = std::env::var("TEMP")
        .or_else(|_| std::env::var("TMP"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("C:\\Windows\\Temp"));
    let base = if base.to_string_lossy().is_ascii() {
        base
    } else {
        PathBuf::from("C:\\Windows\\Temp")
    };
    let dir = base.join("rcr_build_res");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// 路径转正斜杠：rc.exe 的字符串支持 C 转义，反斜杠会被当转义符吃掉
fn slash(p: &std::path::Path) -> String {
    p.display().to_string().replace('\\', "/")
}

fn build_video_effects(out: &std::path::Path) {
    let compiler = find_sdk_tool("fxc.exe").expect("Windows SDK HLSL compiler (fxc.exe)");
    let work = ascii_temp_dir().join(out.parent().unwrap().file_name().unwrap());
    std::fs::create_dir_all(work.join("fsr1")).expect("create shader build directory");
    for file in ["video_effects.hlsl", "fsr1/ffx_a.h", "fsr1/ffx_fsr1.h"] {
        std::fs::copy(PathBuf::from("native").join(file), work.join(file))
            .expect("stage Windows video shader");
    }
    for (entry, target) in [
        ("fullscreen_vertex", "vs_5_0"),
        ("spatial_upscale", "ps_5_0"),
        ("spatial_sharpen", "ps_5_0"),
    ] {
        let header = format!("{entry}.inc");
        let status = Command::new(&compiler)
            .current_dir(&work)
            .args(["/nologo", "/WX", "/O3", "/T", target, "/E", entry, "/Fh", &header,
                "/Vn", entry, "video_effects.hlsl"])
            .status()
            .expect("run Windows SDK HLSL compiler");
        assert!(status.success(), "failed to compile video shader {entry}");
        std::fs::copy(work.join(&header), out.join(header)).expect("copy compiled video shader");
    }
}

fn main() {
    let target = std::env::var("TARGET").unwrap();
    let policy = format!("native/core/{target}.bin");
    println!("cargo:rerun-if-changed={policy}");
    let object = PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("video_policy.o");
    std::fs::copy(&policy, &object).unwrap_or_else(|err| panic!("video policy {target}: {err}"));
    cc::Build::new().object(object).compile("rcr_video_policy");
    println!("cargo:rerun-if-env-changed=RCR_GITHUB_CLIENT_ID");
    println!("cargo:rerun-if-env-changed=RCR_ACCOUNT_ISSUER");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rerun-if-changed=native/macos_host.m");
        println!("cargo:rerun-if-changed=native/macos_chroma.m");
        println!("cargo:rerun-if-changed=native/macos_encoder.m");
        println!("cargo:rerun-if-changed=native/macos_decoder.m");
        println!("cargo:rerun-if-changed=native/macos_video_present.m");
        println!("cargo:rerun-if-changed=native/macos_video_present_color.h");
        cc::Build::new()
            .file("native/macos_video_present.m")
            .file("native/macos_encoder.m")
            .file("native/macos_decoder.m")
            .file("native/macos_host.m")
            .file("native/macos_chroma.m")
            .flag("-fobjc-arc")
            .compile("rcr_macos_host");
        for framework in ["AppKit", "CoreGraphics", "CoreMedia", "CoreVideo", "Foundation", "VideoToolbox", "Metal", "OpenGL", "IOSurface"] {
            println!("cargo:rustc-link-lib=framework={framework}");
        }
        return;
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    println!("cargo:rerun-if-changed=native");
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    build_video_effects(&out_dir);
    cc::Build::new()
        .cpp(true)
        .std("c++17")
        .flag_if_supported("/utf-8")
        .flag_if_supported("/EHsc")
        .include(&out_dir)
        .files([
            "native/video_plane.cpp",
            "native/video_effects_test.cpp",
            "native/mf_encoder.cpp",
            "native/mf_decoder.cpp",
            "native/mf_encoder_capabilities.cpp",
        ])
        .compile("rcr_mf_video");
    for library in [
        "dcomp", "mf", "mfplat", "mfuuid", "d3d11", "dxgi", "dxguid", "ole32", "oleaut32",
    ] {
        println!("cargo:rustc-link-lib={library}");
    }
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-lib=delayimp");
        println!("cargo:rustc-link-arg=/DELAYLOAD:mfplat.dll");
    }
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let icon = manifest.join("app.ico");
    let manifest_file = manifest.join("app.manifest");
    if !icon.exists() || !manifest_file.exists() {
        return;
    }

    println!("cargo:rerun-if-changed=app.ico");
    println!("cargo:rerun-if-changed=app.manifest");
    println!("cargo:rerun-if-changed=build.rs");

    let Some(rc) = find_sdk_tool("rc.exe") else {
        println!("cargo:warning=未找到 rc.exe，跳过图标资源（功能不受影响）");
        return;
    };

    let res = out_dir.join("app.res");

    let work = ascii_temp_dir();
    let icon_a = work.join("app.ico");
    let manifest_a = work.join("app.manifest");
    if std::fs::copy(&icon, &icon_a).is_err() || std::fs::copy(&manifest_file, &manifest_a).is_err()
    {
        println!("cargo:warning=复制资源到 ASCII 临时目录失败，跳过图标");
        return;
    }

    let version = env!("CARGO_PKG_VERSION");
    let version_component = |component: &str| {
        std::env::var(component)
            .expect("Cargo package version component is missing")
            .parse::<u16>()
            .expect("PE version components must fit in 16 bits")
    };
    let major = version_component("CARGO_PKG_VERSION_MAJOR");
    let minor = version_component("CARGO_PKG_VERSION_MINOR");
    let patch = version_component("CARGO_PKG_VERSION_PATCH");

    // rc.exe 会解析字符串里的 C 风格转义。资源路径使用正斜杠。
    let rc_src = format!(
        r#"1 ICON "{}"
1 24 "{}"
1 VERSIONINFO
FILEVERSION {major},{minor},{patch},0
PRODUCTVERSION {major},{minor},{patch},0
FILEOS 0x40004L
FILETYPE 0x1L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904B0"
        BEGIN
            VALUE "FileVersion", "{version}\0"
            VALUE "ProductVersion", "{version}\0"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x0409, 1200
    END
END
"#,
        slash(&icon_a),
        slash(&manifest_a)
    );
    let rc_file = work.join("app.rc");
    if std::fs::write(&rc_file, rc_src).is_err() {
        println!("cargo:warning=写 .rc 失败，跳过图标");
        return;
    }

    let status = Command::new(&rc)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res)
        .arg(&rc_file)
        .status();

    match status {
        Ok(s) if s.success() && res.exists() => {
            // .res 交给链接器，图标和清单一起进 exe
            println!("cargo:rustc-link-arg-bin=rcr={}", res.display());
        }
        other => println!(
            "cargo:warning=rc.exe 未能生成资源（{:?}），跳过图标",
            other.map(|s| s.code())
        ),
    }
}
