#!/usr/bin/env -S cargo +nightly -Zscript
---
[package]
edition = "2021"
---
//! build-cronet — cronet library build orchestration (single-file cargo script).
//!
//! A faithful port of the former Go/bash tool. Depends only on the Rust
//! standard library, so `cargo -Zscript` compiles it with no network access.
//! It drives naiveproxy's get-clang.sh, then `gn gen` + `ninja`, and packages
//! the resulting .a/.so/.dylib/.dll into lib/ + include/.
//!
//! Subcommands:
//!   build              gn gen + ninja  -> libcronet.{a,so,dylib,dll}
//!   package            copy libs/headers into lib/ + include/, dump link flags
//!   download-toolchain download clang + sysroot without building
//!   env                print CC/CXX/CGO_LDFLAGS for cross-compiling consumers
//!   print-config       (debug) print the resolved config + gn args, run nothing
//!
//! Flags: --target <list> (comma separated; empty = host, "all" = every target)
//!        --libc <glibc|musl>   musl => static OpenWrt/musl Linux build
//!        --export              (env only) prefix output with `export `

mod boringssl;
mod windows_crt;

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{exit, Command};

const ALL_SPECS: &[&str] = &[
    "linux/amd64", "linux/arm64", "linux/386", "linux/arm", "linux/loong64",
    "linux/mipsle", "linux/mips64le", "linux/riscv64",
    "darwin/amd64", "darwin/arm64", "windows/amd64", "windows/arm64",
    "windows/amd64/md", "windows/arm64/md",
    "ios/arm64", "ios/arm64/simulator", "ios/amd64",
    "tvos/arm64", "tvos/arm64/simulator", "tvos/amd64",
    "android/arm64", "android/amd64", "android/arm", "android/386",
];

fn log(msg: &str) {
    eprintln!("[build] {msg}");
}

fn die(msg: &str) -> ! {
    eprintln!("[build] ERROR: {msg}");
    exit(1);
}

// ---------------------------------------------------------------------------
// Host detection
// ---------------------------------------------------------------------------

fn host_goos() -> &'static str {
    match env::consts::OS {
        "linux" => "linux",
        "macos" => "darwin",
        "windows" => "windows",
        _ => "unknown",
    }
}

fn host_goarch() -> &'static str {
    match env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "386",
        "arm" => "arm",
        "loongarch64" => "loong64",
        "riscv64" => "riscv64",
        "mips64" => "mips64le",
        "mips" => "mipsle",
        other => other,
    }
}

fn arch_to_cpu(arch: &str) -> String {
    match arch {
        "amd64" => "x64",
        "arm64" => "arm64",
        "386" => "x86",
        "arm" => "arm",
        "loong64" => "loong64",
        "mipsle" => "mipsel",
        "mips64le" => "mips64el",
        other => other,
    }
    .to_string()
}

// ---------------------------------------------------------------------------
// Target resolution
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct Target {
    os: String,          // gn target_os: linux, mac, win, android, ios, openwrt
    cpu: String,         // gn target_cpu: x64, arm64, x86, arm, ...
    goos: String,        // Go GOOS
    arch: String,        // Go GOARCH
    dynamic_crt: bool,   // Windows /MD variant; existing targets retain /MT
    libc: String,        // "" or "musl"
    platform: String,    // Apple: iphoneos | tvos
    environment: String, // Apple: device | simulator
}

fn resolve_target(spec: &str, libc: &str) -> Target {
    let owned;
    let spec = if spec.is_empty() {
        owned = format!("{}/{}", host_goos(), host_goarch());
        owned.as_str()
    } else {
        spec
    };

    let parts: Vec<&str> = spec.split('/').collect();
    if parts.len() < 2 || parts.len() > 3 {
        die(&format!("invalid target format: {spec} (expected os/arch or os/arch/variant)"));
    }
    let goos = parts[0];
    let goarch = parts[1];
    let variant = if parts.len() == 3 { parts[2] } else { "" };

    if goos == "ios" || goos == "tvos" {
        return resolve_apple(goos, goarch, variant);
    }

    let mut t = Target::default();
    t.goos = goos.to_string();
    t.arch = goarch.to_string();
    t.cpu = arch_to_cpu(goarch);
    if goos == "windows" {
        t.dynamic_crt = match variant {
            "" => false,
            "md" => true,
            _ => die("Windows variant must be empty (/MT) or md (/MD)"),
        };
    }
    t.os = match goos {
        "linux" => "linux",
        "darwin" => "mac",
        "windows" => "win",
        "android" => "android",
        _ => die(&format!("unsupported target: {spec}")),
    }
    .to_string();

    if !libc.is_empty() && libc != "glibc" {
        if libc != "musl" {
            die(&format!("invalid libc: {libc} (expected glibc or musl)"));
        }
        if goos != "linux" {
            die(&format!("--libc=musl is only supported for Linux targets, not {goos}"));
        }
        t.os = "openwrt".to_string();
        t.libc = "musl".to_string();
    }
    t
}

fn resolve_apple(goos: &str, goarch: &str, variant: &str) -> Target {
    let mut t = Target::default();
    t.goos = "ios".to_string();
    t.os = "ios".to_string();
    t.arch = goarch.to_string();
    t.cpu = arch_to_cpu(goarch);
    t.platform = if goos == "tvos" { "tvos" } else { "iphoneos" }.to_string();
    t.environment = if variant == "simulator" {
        "simulator"
    } else if goarch == "amd64" {
        "simulator"
    } else {
        "device"
    }
    .to_string();
    t
}

fn format_target(t: &Target) -> String {
    if !t.platform.is_empty() {
        let pn = if t.platform == "tvos" { "tvOS" } else { "iOS" };
        if t.environment == "simulator" {
            format!("{pn} Simulator {}", t.arch)
        } else {
            format!("{pn} {}", t.arch)
        }
    } else if t.libc == "musl" {
        format!("{}/{} (musl)", t.goos, t.arch)
    } else {
        format!("{}/{}", t.goos, t.arch)
    }
}

fn output_dir(t: &Target) -> String {
    if !t.platform.is_empty() {
        let mut d = format!("out/cronet-{}-{}", t.platform, t.cpu);
        if t.environment == "simulator" {
            d.push_str("-simulator");
        }
        d
    } else {
        format!("out/cronet-{}-{}{}", t.os, t.cpu, if t.dynamic_crt { "-md" } else { "" })
    }
}

fn lib_dir_name(t: &Target) -> String {
    let osn = if t.platform == "tvos" { "tvos".to_string() } else { t.goos.clone() };
    let mut n = format!("{osn}_{}", t.arch);
    if t.environment == "simulator" {
        n.push_str("_simulator");
    }
    if t.libc == "musl" {
        n.push_str("_musl");
    }
    if t.dynamic_crt {
        n.push_str("_md");
    }
    n
}

// ---------------------------------------------------------------------------
// Apple dynamic library
// ---------------------------------------------------------------------------

/// Mach-O symbols exported by the Apple dylib. Mach-O keeps the leading
/// underscore, and everything outside the public C API must stay private so an
/// embedding application can link another copy of Chromium or BoringSSL.
const APPLE_EXPORTED_SYMBOLS: &str = "_Cronet_*\n_bidirectional_stream_*\n";

/// Apple platforms that get a `libcronet.dylib`. tvOS keeps the static archive
/// only, so the platform check must not be based on `is_ios` alone.
fn apple_shared_library(t: &Target) -> bool {
    t.os == "mac" || t.platform == "iphoneos"
}

fn write_apple_exports(src: &Path, outdir: &str) -> Result<(), Box<dyn std::error::Error>> {
    let dir = src.join(outdir);
    fs::create_dir_all(&dir)?;
    let path = dir.join("cronet_exports.txt");
    if fs::read_to_string(&path).ok().as_deref() != Some(APPLE_EXPORTED_SYMBOLS) {
        fs::write(&path, APPLE_EXPORTED_SYMBOLS)?;
    }
    Ok(())
}

/// Enable the existing `cronet` shared library for Apple, with an `@rpath`
/// install name and an exported symbols list equivalent to the Linux version
/// script. Applied in the build checkout, like the BoringSSL and Windows CRT
/// patches, so the naiveproxy submodule stays clean.
fn patched_cronet_gn(source: &str) -> Result<String, String> {
    if source.contains("cronet_apple_exports") {
        return Ok(source.to_owned());
    }
    let mut result = source.to_owned();

    let args_anchor = "  # If set to true, this will remove histogram manager to reduce binary size.\n  disable_histogram_support = true\n}";
    if result.matches(args_anchor).count() != 1 {
        return Err("Cronet GN declare_args anchor changed".into());
    }
    result = result.replace(
        args_anchor,
        "  # If set to true, this will remove histogram manager to reduce binary size.\n  disable_histogram_support = true\n\n  # Optional Mach-O exported symbols list for the Apple shared library.\n  cronet_apple_exports = \"\"\n}",
    );

    let condition = "  if (is_win || is_linux) {\n    shared_library(\"cronet\") {";
    if result.matches(condition).count() != 1 {
        return Err("Cronet GN shared library condition changed".into());
    }
    result = result.replace(
        condition,
        "  if (is_win || is_linux || is_mac || is_ios) {\n    shared_library(\"cronet\") {",
    );

    let linux_ldflags = "      if (is_linux) {\n        inputs = [ \"cronet_exports.lst\" ]\n        ldflags =\n            [ \"-Wl,--version-script=\" + rebase_path(\"cronet_exports.lst\") ]\n      }";
    if result.matches(linux_ldflags).count() != 1 {
        return Err("Cronet GN Linux export anchor changed".into());
    }
    result = result.replace(
        linux_ldflags,
        "      if (is_linux) {\n        inputs = [ \"cronet_exports.lst\" ]\n        ldflags =\n            [ \"-Wl,--version-script=\" + rebase_path(\"cronet_exports.lst\") ]\n      }\n\n      # Apple dylibs need a stable @rpath install name, and the public C API\n      # must be selected with a Mach-O exported symbols list.\n      if (is_mac || is_ios) {\n        ldflags = [ \"-Wl,-install_name,@rpath/libcronet.dylib\" ]\n        if (cronet_apple_exports != \"\") {\n          ldflags += [\n            \"-Wl,-exported_symbols_list,\" +\n                rebase_path(cronet_apple_exports, root_build_dir),\n          ]\n        }\n      }",
    );
    Ok(result)
}

fn patch_cronet_gn(src: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let path = src.join("components/cronet/BUILD.gn");
    let source = fs::read_to_string(&path)?.replace("\r\n", "\n");
    let result = patched_cronet_gn(&source)?;
    if result != source {
        fs::write(path, result)?;
    }
    Ok(())
}

// Match the iOS I/O pump selected in base/BUILD.gn. Cronet and tvOS build
// MessagePumpIOSForIO, so the kqueue timer feature has nothing to initialize.
fn patch_ios_pump_features(src: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let path = src.join("base/features.cc");
    let source = fs::read_to_string(&path)?.replace("\r\n", "\n");
    let old = "#if !BUILDFLAG(IS_IOS) || !BUILDFLAG(USE_BLINK)";
    let new = "#if !BUILDFLAG(IS_IOS) || (!BUILDFLAG(USE_BLINK) && !BUILDFLAG(CRONET_BUILD) && !BUILDFLAG(IS_IOS_TVOS))";
    let header = "#include \"base/message_loop/ios_cronet_buildflags.h\"";
    if source.contains(header) && source.matches(new).count() == 2 {
        return Ok(());
    }
    let anchor = "#include \"base/message_loop/message_pump_apple.h\"";
    if source.matches(anchor).count() != 1 || source.matches(old).count() != 2 {
        return Err("base/features.cc kqueue initialization changed".into());
    }
    fs::write(path, source.replace(anchor, &format!("{header}\n{anchor}")).replace(old, new))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// OpenWrt / musl + sysroot + clang config
// ---------------------------------------------------------------------------

struct Openwrt {
    target: &'static str,
    subtarget: &'static str,
    arch: &'static str,
    release: &'static str,
    gcc: &'static str,
    extra: Vec<&'static str>,
}

fn openwrt_config(t: &Target) -> Openwrt {
    match t.cpu.as_str() {
        "x64" => Openwrt { target: "x86", subtarget: "64", arch: "x86_64", release: "23.05.5", gcc: "12.3.0", extra: vec![] },
        "arm64" => Openwrt { target: "armsr", subtarget: "armv8", arch: "aarch64", release: "23.05.5", gcc: "12.3.0", extra: vec![] },
        "x86" => Openwrt { target: "x86", subtarget: "generic", arch: "i386_pentium4", release: "23.05.5", gcc: "12.3.0", extra: vec![] },
        "arm" => Openwrt { target: "armsr", subtarget: "armv7", arch: "arm_cortex-a15_neon-vfpv4", release: "23.05.5", gcc: "12.3.0", extra: vec![] },
        "loong64" => Openwrt { target: "loongarch64", subtarget: "generic", arch: "loongarch64", release: "24.10.5", gcc: "13.3.0", extra: vec![] },
        "mipsel" => Openwrt { target: "ramips", subtarget: "rt305x", arch: "mipsel_24kc", release: "23.05.5", gcc: "12.3.0", extra: vec![r#"mips_float_abi="soft""#, r#"mips_arch_variant="r2""#] },
        "riscv64" => Openwrt { target: "sifiveu", subtarget: "generic", arch: "riscv64", release: "23.05.5", gcc: "12.3.0", extra: vec![] },
        other => die(&format!("unsupported CPU for musl: {other}")),
    }
}

fn glibc_sysroot_path(src: &Path, cpu: &str) -> PathBuf {
    let (arch, rel) = match cpu {
        "x64" => ("amd64", "bullseye"),
        "arm64" => ("arm64", "bullseye"),
        "x86" => ("i386", "bullseye"),
        "arm" => ("armhf", "bullseye"),
        "loong64" => ("loong64", "sid"),
        "mipsel" => ("mipsel", "bullseye"),
        "mips64el" => ("mips64el", "bullseye"),
        "riscv64" => ("riscv64", "trixie"),
        other => die(&format!("no sysroot for cpu: {other}")),
    };
    src.join(format!("out/sysroot-build/{rel}/{rel}_{arch}_staging"))
}

fn sysroot_path(src: &Path, t: &Target) -> PathBuf {
    if t.libc == "musl" {
        let ow = openwrt_config(t);
        src.join(format!("out/sysroot-build/openwrt/{}/{}", ow.release, ow.arch))
    } else {
        glibc_sysroot_path(src, &t.cpu)
    }
}

fn clang_target(t: &Target) -> &'static str {
    if t.libc == "musl" {
        return match t.cpu.as_str() {
            "x64" => "x86_64-openwrt-linux-musl",
            "arm64" => "aarch64-openwrt-linux-musl",
            "x86" => "i486-openwrt-linux-musl",
            "arm" => "arm-openwrt-linux-musleabi",
            "loong64" => "loongarch64-openwrt-linux-musl",
            "mipsel" => "mipsel-openwrt-linux-musl",
            "riscv64" => "riscv64-openwrt-linux-musl",
            _ => "",
        };
    }
    match t.cpu.as_str() {
        "x64" => "x86_64-linux-gnu",
        "arm64" => "aarch64-linux-gnu",
        "x86" => "i686-linux-gnu",
        "arm" => "arm-linux-gnueabihf",
        "loong64" => "loongarch64-linux-gnu",
        "mipsel" => "mipsel-linux-gnu",
        "mips64el" => "mips64el-linux-gnuabi64",
        "riscv64" => "riscv64-linux-gnu",
        _ => "",
    }
}

// ---------------------------------------------------------------------------
// Process helpers
// ---------------------------------------------------------------------------

fn run(dir: &Path, program: &str, args: &[&str], envs: &[(&str, &str)]) {
    let mut c = Command::new(program);
    c.current_dir(dir).args(args);
    for (k, v) in envs {
        c.env(k, v);
    }
    let status = c
        .status()
        .unwrap_or_else(|e| die(&format!("failed to spawn {program}: {e}")));
    if !status.success() {
        die(&format!("command failed: {program} {}", args.join(" ")));
    }
}

/// Locate a real bash to run get-clang.sh. On Windows a bare `bash` resolves to
/// C:\Windows\System32\bash.exe (WSL), which has no distro on CI runners, so we
/// must use Git's bash explicitly.
fn bash_program() -> String {
    if cfg!(windows) {
        let candidates = [
            r"C:\Program Files\Git\bin\bash.exe",
            r"C:\Program Files\Git\usr\bin\bash.exe",
            r"C:\Program Files (x86)\Git\bin\bash.exe",
        ];
        for c in candidates {
            if Path::new(c).is_file() {
                return c.to_string();
            }
        }
        if let Some(path) = env::var_os("PATH") {
            for dir in env::split_paths(&path) {
                let lower = dir.to_string_lossy().to_lowercase();
                if lower.contains(r"\windows\system32") || lower.contains(r"\windows\sysnative") {
                    continue; // skip WSL's bash
                }
                let cand = dir.join("bash.exe");
                if cand.is_file() {
                    return cand.to_string_lossy().to_string();
                }
            }
        }
    }
    "bash".to_string()
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let exts: &[&str] = if cfg!(windows) { &["", ".exe", ".bat", ".cmd"] } else { &[""] };
    let path = env::var_os("PATH")?;
    for dir in env::split_paths(&path) {
        for ext in exts {
            let cand = dir.join(format!("{name}{ext}"));
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Toolchain
// ---------------------------------------------------------------------------

fn run_get_clang(src: &Path, t: &Target) {
    let bash = bash_program();

    if host_goos() == "linux" && (t.os == "linux" || t.os == "android" || t.os == "openwrt") {
        let hcpu = arch_to_cpu(host_goarch());
        let host_flags = format!("target_os=\"linux\" target_cpu=\"{hcpu}\"");
        log(&format!("get-clang.sh (host sysroot) EXTRA_FLAGS={host_flags}"));
        run(src, &bash, &["./get-clang.sh"], &[("EXTRA_FLAGS", &host_flags)]);

        let host_src = glibc_sysroot_path(src, &hcpu);
        let host_dst = src.join("build/linux/debian_bullseye_amd64-sysroot");
        if !host_dst.exists() {
            log(&format!("symlink host sysroot {} -> {}", host_dst.display(), host_src.display()));
            symlink_dir(&host_src, &host_dst);
        }
    }

    let extra = format!("target_os=\"{}\" target_cpu=\"{}\"", t.os, t.cpu);
    if t.os == "openwrt" {
        let ow = openwrt_config(t);
        let owf = format!(
            "target=\"{}\" subtarget=\"{}\" arch=\"{}\" release=\"{}\" gcc_ver=\"{}\"",
            ow.target, ow.subtarget, ow.arch, ow.release, ow.gcc
        );
        log(&format!("get-clang.sh EXTRA_FLAGS={extra} OPENWRT_FLAGS={owf}"));
        run(src, &bash, &["./get-clang.sh"], &[("EXTRA_FLAGS", &extra), ("OPENWRT_FLAGS", &owf)]);
    } else {
        log(&format!("get-clang.sh EXTRA_FLAGS={extra}"));
        run(src, &bash, &["./get-clang.sh"], &[("EXTRA_FLAGS", &extra)]);
    }
}

#[cfg(unix)]
fn symlink_dir(src: &Path, dst: &Path) {
    std::os::unix::fs::symlink(src, dst).unwrap_or_else(|e| die(&format!("failed to create symlink: {e}")));
}

#[cfg(not(unix))]
fn symlink_dir(_src: &Path, _dst: &Path) {
    // Host-sysroot symlinking only happens on a Linux host; unreachable elsewhere.
}

// ---------------------------------------------------------------------------
// gn args + build
// ---------------------------------------------------------------------------

fn build_gn_args(src: &Path, t: &Target) -> Vec<String> {
    let base = [
        "is_official_build=true",
        "is_debug=false",
        "is_clang=true",
        "use_clang_modules=false",
        "use_thin_lto=false",
        "fatal_linker_warnings=false",
        "treat_warnings_as_errors=false",
        "is_cronet_build=true",
        "use_udev=false",
        "use_aura=false",
        "use_ozone=false",
        "use_gio=false",
        "use_glib=false",
        "use_kerberos=false",
        "disable_zstd_filter=false",
        "enable_reporting=false",
        "enable_bracketed_proxy_uris=true",
        "enable_quic_proxy_support=true",
        "use_nss_certs=false",
        "enable_backup_ref_ptr_support=false",
        "enable_dangling_raw_ptr_checks=false",
        "exclude_unwind_tables=true",
        "enable_resource_allowlist_generation=false",
        "symbol_level=0",
        "enable_dsyms=false",
        "optimize_for_size=true",
    ];
    let mut args: Vec<String> = base.iter().map(|s| s.to_string()).collect();
    args.push(format!("target_os=\"{}\"", t.os));
    args.push(format!("target_cpu=\"{}\"", t.cpu));

    match t.os.as_str() {
        "mac" => args.push("use_sysroot=false".to_string()),
        "linux" => {
            let sp = sysroot_path(src, t);
            let rel = sp
                .strip_prefix(src)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| sp.to_string_lossy().to_string());
            args.push("use_sysroot=true".to_string());
            args.push(format!("target_sysroot=\"//{rel}\""));
            if t.cpu == "x64" {
                args.push("use_cfi_icall=false".to_string());
                args.push("is_cfi=false".to_string());
            }
        }
        "openwrt" => {
            let ow = openwrt_config(t);
            let sd = format!("out/sysroot-build/openwrt/{}/{}", ow.release, ow.arch);
            args.push("use_sysroot=true".to_string());
            args.push(format!("target_sysroot=\"//{sd}\""));
            args.push("build_static=true".to_string());
            args.push("use_allocator_shim=false".to_string());
            args.push("use_partition_alloc=false".to_string());
            for e in ow.extra {
                args.push(e.to_string());
            }
            if t.cpu == "x64" {
                args.push("use_cfi_icall=false".to_string());
                args.push("is_cfi=false".to_string());
            }
        }
        "win" => {
            args.push("use_sysroot=false".to_string());
            args.push(format!("cronet_dynamic_crt={}", t.dynamic_crt));
            if t.dynamic_crt {
                // The static CRT allocator shim overrides /MT internals. /MD
                // consumers must use their shared CRT allocator instead.
                args.push("use_allocator_shim=false".to_string());
            }
        },
        "android" => {
            args.push("use_sysroot=false".to_string());
            args.push("default_min_sdk_version=23".to_string());
        }
        "ios" => {
            let plat = if t.platform.is_empty() { "iphoneos" } else { &t.platform };
            let envv = if t.environment.is_empty() { "device" } else { &t.environment };
            args.push("use_sysroot=false".to_string());
            args.push("ios_enable_code_signing=false".to_string());
            args.push(format!("target_platform=\"{plat}\""));
            args.push(format!("target_environment=\"{envv}\""));
            args.push("ios_deployment_target=\"15.0\"".to_string());
            args.push("enable_built_in_dns=true".to_string());
            args.push("ios_partition_alloc_enabled=false".to_string());
        }
        _ => {}
    }

    // Compiler cache wrapper: prefer sccache, fall back to ccache.
    if let Some(p) = find_in_path("sccache").or_else(|| find_in_path("ccache")) {
        args.push(format!("cc_wrapper=\"{}\"", p.to_string_lossy()));
    }

    args
}

fn compile_target(src: &Path, t: &Target) {
    run_get_clang(src, t);
    boringssl::ensure_tools(src).unwrap_or_else(|e| die(&format!("BoringSSL tool setup failed: {e}")));
    boringssl::patch_gn(src).unwrap_or_else(|e| die(&format!("BoringSSL GN integration failed: {e}")));

    if t.goos == "windows" {
        windows_crt::patch_gn(src).unwrap_or_else(|e| die(&format!("Windows CRT integration failed: {e}")));
    }
    let outdir = output_dir(t);
    if t.os == "ios" {
        patch_ios_pump_features(src).unwrap_or_else(|e| die(&format!("iOS message pump integration failed: {e}")));
    }
    if apple_shared_library(t) {
        patch_cronet_gn(src).unwrap_or_else(|e| die(&format!("Apple dylib GN integration failed: {e}")));
        write_apple_exports(src, &outdir)
            .unwrap_or_else(|e| die(&format!("Apple dylib export list generation failed: {e}")));
    }
    let common_args = build_gn_args(src, t).join(" ");
    let mut gn_args = format!("{common_args} cronet_boringssl_prefix=true");
    if apple_shared_library(t) {
        gn_args.push_str(&format!(" cronet_apple_exports=\"//{outdir}/cronet_exports.txt\""));
    }

    let gn = if host_goos() == "windows" {
        src.join("gn/out/gn.exe")
    } else {
        src.join("gn/out/gn")
    };
    let gn_str = gn.to_string_lossy().to_string();

    // Bootstrap only BoringSSL in a separate directory. Its target-specific
    // exports include assembly routines and the Windows TLS callback variable.
    let bootstrap = format!("{outdir}-bssl-symbols");
    let bootstrap_args = format!("--args={common_args} cronet_boringssl_prefix=false");
    let bootstrap_env = if host_goos() == "windows" {
        vec![("DEPOT_TOOLS_WIN_TOOLCHAIN", "0")]
    } else {
        vec![]
    };
    run(src, &gn_str, &["gen", &bootstrap, &bootstrap_args], &bootstrap_env);
    run(src, "ninja", &["-C", &bootstrap, "boringssl"], &[]);
    boringssl::generate_headers(src, &bootstrap, &outdir, matches!(t.goos.as_str(), "darwin" | "ios" | "tvos"))
        .unwrap_or_else(|e| die(&format!("BoringSSL prefix generation failed: {e}")));

    log(&format!("gn gen {outdir}"));
    let args_flag = format!("--args={gn_args}");
    let gen_args = ["gen", outdir.as_str(), args_flag.as_str()];
    if host_goos() == "windows" {
        run(src, &gn_str, &gen_args, &[("DEPOT_TOOLS_WIN_TOOLCHAIN", "0")]);
    } else {
        run(src, &gn_str, &gen_args, &[]);
    }

    log(&format!("ninja -C {outdir} cronet_static"));
    run(src, "ninja", &["-C", &outdir, "cronet_static"], &[]);
    let archive = src.join(&outdir).join(if t.goos == "windows" {
        "obj/components/cronet/cronet_static.lib"
    } else {
        "obj/components/cronet/libcronet_static.a"
    });
    boringssl::verify_archive(src, &archive, matches!(t.goos.as_str(), "darwin" | "ios" | "tvos"))
        .unwrap_or_else(|e| die(&format!("BoringSSL isolation verification failed: {e}")));
    if t.goos == "windows" || (t.goos == "linux" && t.libc != "musl") || apple_shared_library(t) {
        log(&format!("ninja -C {outdir} cronet"));
        run(src, "ninja", &["-C", &outdir, "cronet"], &[]);
    }
    if t.goos == "windows" || t.goos == "linux" {
        // Prove the complete archive can link, including cross-built targets.
        run(src, "ninja", &["-C", &outdir, "cronet_sample"], &[]);
    }
}

// ---------------------------------------------------------------------------
// Package
// ---------------------------------------------------------------------------

fn copy_file(srcf: &Path, dst: &Path) {
    if let Some(p) = dst.parent() {
        let _ = fs::create_dir_all(p);
    }
    fs::copy(srcf, dst)
        .unwrap_or_else(|e| die(&format!("failed to copy {} -> {}: {e}", srcf.display(), dst.display())));
}

fn copy_headers(root: &Path, src: &Path) {
    let inc = root.join("include");
    let _ = fs::create_dir_all(&inc);
    let headers = [
        ("components/cronet/native/include/cronet_c.h", "cronet_c.h"),
        ("components/cronet/native/include/cronet_export.h", "cronet_export.h"),
        ("components/cronet/native/generated/cronet.idl_c.h", "cronet.idl_c.h"),
        ("components/grpc_support/include/bidirectional_stream_c.h", "bidirectional_stream_c.h"),
    ];
    for (s, d) in headers {
        copy_file(&src.join(s), &inc.join(d));
    }
    log("Copied headers to include/");
}

struct LinkFlags {
    libs: Vec<String>,
    frameworks: Vec<String>,
    ldflags: Vec<String>,
}

fn ninja_kv<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let rest = line.trim_start().strip_prefix(key)?;
    let rest = rest.trim_start().strip_prefix('=')?;
    Some(rest.trim_start())
}

fn parse_frameworks(input: &str) -> Vec<String> {
    let toks: Vec<&str> = input.split_whitespace().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        if matches!(toks[i], "-framework" | "-weak_framework") && i + 1 < toks.len() {
            out.push(format!("{} {}", toks[i], toks[i + 1]));
            i += 2;
        } else {
            i += 1;
        }
    }
    out
}

fn extract_link_flags(src: &Path, outdir: &str) -> Option<LinkFlags> {
    let ninja = src.join(outdir).join("obj/components/cronet/cronet_sample.ninja");
    let content = fs::read_to_string(&ninja).ok()?;
    Some(parse_link_flags(&content))
}

fn parse_link_flags(content: &str) -> LinkFlags {
    // GN escapes colons in Ninja values, including MSVC /DEFAULTLIB flags.
    let content = content.replace("$:", ":");
    let mut lf = LinkFlags { libs: vec![], frameworks: vec![], ldflags: vec![] };
    for line in content.lines() {
        if let Some(rest) = ninja_kv(line, "libs") {
            for tok in rest.split_whitespace() {
                if !tok.ends_with(".lds") {
                    lf.libs.push(tok.to_string());
                }
            }
        } else if let Some(rest) = ninja_kv(line, "frameworks") {
            lf.frameworks = parse_frameworks(rest);
        } else if let Some(rest) = ninja_kv(line, "ldflags") {
            for tok in rest.split_whitespace() {
                if let Some(lib) = tok.strip_prefix("/DEFAULTLIB:") {
                    // GN puts libc++'s MSVC exception support here, not in libs.
                    lf.libs.push(lib.to_string());
                } else if tok.starts_with("-Wl,-wrap,") {
                    lf.ldflags.push(tok.to_string());
                }
            }
        }
    }
    lf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apple_static_link_flags_preserve_framework_strength_and_resolver() {
        let flags = parse_link_flags("frameworks = -framework Network -weak_framework CoreTelephony\nlibs = -lresolv");
        assert_eq!(flags.frameworks, ["-framework Network", "-weak_framework CoreTelephony"]);
        assert_eq!(flags.libs, ["-lresolv"]);
    }

    #[test]
    fn windows_crt_variants_have_separate_build_and_package_paths() {
        for arch in ["amd64", "arm64"] {
            let mt = resolve_target(&format!("windows/{arch}"), "");
            let md = resolve_target(&format!("windows/{arch}/md"), "");
            assert!(!mt.dynamic_crt);
            assert!(md.dynamic_crt);
            assert_eq!(output_dir(&md), format!("{}-md", output_dir(&mt)));
            assert_eq!(lib_dir_name(&md), format!("windows_{arch}_md"));
            assert!(build_gn_args(Path::new("."), &md).contains(&"cronet_dynamic_crt=true".into()));
            assert!(build_gn_args(Path::new("."), &mt).contains(&"cronet_dynamic_crt=false".into()));
        }
    }

    #[test]
    fn preserves_msvc_default_libraries_in_either_order() {
        for input in [
            "ldflags = /NOLOGO /DEFAULTLIB:libcpmt.lib\nlibs = kernel32.lib ws2_32.lib",
            "libs = kernel32.lib ws2_32.lib\nldflags = /NOLOGO /DEFAULTLIB:libcpmt.lib",
            "libs = kernel32.lib ws2_32.lib\nldflags = /NOLOGO /DEFAULTLIB$:libcpmt.lib",
        ] {
            let mut libs = parse_link_flags(input).libs;
            libs.sort();
            assert_eq!(libs, ["kernel32.lib", "libcpmt.lib", "ws2_32.lib"]);
        }
    }

    #[test]
    fn preserves_unix_dependencies_without_build_only_flags() {
        let flags = parse_link_flags("libs = -ldl -lpthread exports.lds\nldflags = -Wl,-wrap,memcpy -Wl,--gc-sections");
        assert_eq!(flags.libs, ["-ldl", "-lpthread"]);
        assert_eq!(flags.ldflags, ["-Wl,-wrap,memcpy"]);
    }

    #[test]
    fn apple_dylibs_cover_macos_and_ios_but_not_tvos() {
        for spec in ["darwin/amd64", "darwin/arm64", "ios/arm64", "ios/arm64/simulator", "ios/amd64"] {
            assert!(apple_shared_library(&resolve_target(spec, "")), "{spec}");
        }
        for spec in ["tvos/arm64", "tvos/arm64/simulator", "tvos/amd64", "android/arm64", "linux/amd64", "windows/amd64"] {
            assert!(!apple_shared_library(&resolve_target(spec, "")), "{spec}");
        }
        assert_eq!(lib_dir_name(&resolve_target("ios/amd64", "")), "ios_amd64_simulator");
        assert_eq!(lib_dir_name(&resolve_target("darwin/arm64", "")), "darwin_arm64");
    }

    #[test]
    fn apple_gn_patch_adds_an_rpath_dylib_with_public_api_exports() {
        let source = concat!(
            "declare_args() {\n",
            "  # If set to true, this will remove histogram manager to reduce binary size.\n",
            "  disable_histogram_support = true\n",
            "}\n",
            "\n",
            "  if (is_win || is_linux) {\n",
            "    shared_library(\"cronet\") {\n",
            "      sources = [ \"cronet_global_state_stubs.cc\" ]\n",
            "\n",
            "      if (is_linux) {\n",
            "        inputs = [ \"cronet_exports.lst\" ]\n",
            "        ldflags =\n",
            "            [ \"-Wl,--version-script=\" + rebase_path(\"cronet_exports.lst\") ]\n",
            "      }\n",
            "    }\n",
            "  }\n",
        );
        let result = patched_cronet_gn(source).unwrap();
        assert!(result.contains("if (is_win || is_linux || is_mac || is_ios)"));
        assert!(result.contains("cronet_apple_exports = \"\""));
        assert!(result.contains("\"-Wl,-install_name,@rpath/libcronet.dylib\""));
        assert!(result.contains("\"-Wl,-exported_symbols_list,\""));
        assert!(result.contains("rebase_path(cronet_apple_exports, root_build_dir)"));
        assert_eq!(patched_cronet_gn(&result).unwrap(), result);
        assert!(patched_cronet_gn(&source.replace("shared_library(\"cronet\")", "shared_library(\"renamed\")")).is_err());
    }

    #[test]
    fn apple_export_list_keeps_only_the_public_c_api() {
        assert_eq!(APPLE_EXPORTED_SYMBOLS, "_Cronet_*\n_bidirectional_stream_*\n");
    }
}

fn write_link_flags(src: &Path, t: &Target, td: &Path, outdir: &str) {
    let lf = match extract_link_flags(src, outdir) {
        Some(x) => x,
        None => {
            log(&format!("Warning: could not extract link flags for {}", format_target(t)));
            return;
        }
    };
    if t.goos == "windows" {
        let expected = if t.dynamic_crt { "msvcprt.lib" } else { "libcpmt.lib" };
        if !lf.libs.iter().any(|lib| lib == expected) {
            die(&format!("Windows CRT metadata is missing {expected}"));
        }
    }
    let mut out = String::new();
    if !lf.ldflags.is_empty() {
        out.push_str(&format!("# ldflags\n{}\n", lf.ldflags.join(" ")));
    }
    if !lf.libs.is_empty() {
        out.push_str(&format!("# libs\n{}\n", lf.libs.join(" ")));
    }
    if !lf.frameworks.is_empty() {
        out.push_str(&format!("# frameworks\n{}\n", lf.frameworks.join(" ")));
    }
    if t.goos == "linux" && t.libc == "musl" {
        out.push_str("# extra\n-static\n");
    }
    if out.is_empty() {
        return;
    }
    fs::write(td.join("link_flags.txt"), out)
        .unwrap_or_else(|e| die(&format!("failed to write link_flags.txt: {e}")));
    log(&format!("Wrote link flags for {}", format_target(t)));
}

/// Ad-hoc sign a packaged Mach-O dylib. Apple silicon refuses to map unsigned
/// code, so the installer copy must carry at least an ad-hoc signature. Apps
/// embedding the dylib replace it with their own signature.
fn adhoc_sign(path: &Path) {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "libcronet.dylib".to_string());
    log(&format!("codesign --force --sign - {name}"));
    run(dir, "codesign", &["--force", "--sign", "-", &name], &[]);
}

fn package_target(root: &Path, src: &Path, t: &Target) {
    let name = lib_dir_name(t);
    let td = root.join("lib").join(&name);
    let _ = fs::create_dir_all(&td);
    let outdir = output_dir(t);

    if t.goos == "windows" {
        let s = src.join(&outdir).join("cronet.dll");
        if s.is_file() {
            copy_file(&s, &td.join("libcronet.dll"));
            log(&format!("Copied DLL for {}/{}", t.goos, t.arch));
        } else {
            log(&format!("Warning: DLL not found for {}/{}, skipping", t.goos, t.arch));
        }
        let archive = src.join(&outdir).join("obj/components/cronet/cronet_static.lib");
        copy_file(&archive, &td.join("cronet.lib"));
        write_link_flags(src, t, &td, &outdir);
        log(&format!("Packaged lib/{name}"));
        return;
    }

    let ss = src.join(&outdir).join("obj/components/cronet/libcronet_static.a");
    if ss.is_file() {
        copy_file(&ss, &td.join("libcronet.a"));
        log(&format!("Copied static library for {}", format_target(t)));
    } else {
        log(&format!("Warning: static library not found for {}, skipping", format_target(t)));
    }

    if t.goos == "linux" && t.libc != "musl" {
        let so = src.join(&outdir).join("libcronet.so");
        if so.is_file() {
            copy_file(&so, &td.join("libcronet.so"));
            log(&format!("Copied shared library for {}", format_target(t)));
        }
    }

    if apple_shared_library(t) {
        let dylib = src.join(&outdir).join("libcronet.dylib");
        if dylib.is_file() {
            let dest = td.join("libcronet.dylib");
            copy_file(&dylib, &dest);
            adhoc_sign(&dest);
            log(&format!("Copied shared library for {}", format_target(t)));
        } else {
            log(&format!("Warning: dylib not found for {}, skipping", format_target(t)));
        }
    }

    write_link_flags(src, t, &td, &outdir);
    log(&format!("Packaged lib/{name}"));
}

// ---------------------------------------------------------------------------
// env
// ---------------------------------------------------------------------------

fn shell_quote(s: &str, export: bool) -> String {
    if export && s.chars().any(|c| " \t\n\"'\\$".contains(c)) {
        format!("\"{}\"", s.replace('"', "\\\""))
    } else {
        s.to_string()
    }
}

fn print_env(src: &Path, t: &Target, export: bool) {
    if t.goos == "windows" {
        die("env command is not supported for Windows (use the prebuilt DLL)");
    }
    let prefix = if export { "export " } else { "" };

    if t.goos == "linux" {
        let mut ld = vec!["-fuse-ld=lld".to_string()];
        if matches!(t.arch.as_str(), "386" | "arm" | "loong64" | "mipsle" | "mips64le") {
            ld.push("-Wl,-no-pie".to_string());
        }
        if (t.arch == "mipsle" || t.arch == "mips64le") && t.libc != "musl" {
            ld.push("-Wl,-z,execstack".to_string());
        }
        println!("{prefix}CGO_LDFLAGS={}", shell_quote(&ld.join(" "), export));

        let clang = src.join("third_party/llvm-build/Release+Asserts/bin/clang");
        let ct = clang_target(t);
        let sp = sysroot_path(src, t);
        let cc = format!("{} --target={ct} --sysroot={}", clang.display(), sp.display());
        let cxx = format!("{}++ --target={ct} --sysroot={}", clang.display(), sp.display());
        println!("{prefix}CC={}", shell_quote(&cc, export));
        println!("{prefix}CXX={}", shell_quote(&cxx, export));
        println!("{prefix}QEMU_LD_PREFIX={}", sp.display());
    }
}

fn print_config(src: &Path, t: &Target) {
    let opt = |s: &str| if s.is_empty() { "-".to_string() } else { s.to_string() };
    println!(
        "spec: os={} cpu={} goos={} arch={} libc={} platform={} env={}",
        t.os, t.cpu, t.goos, t.arch, opt(&t.libc), opt(&t.platform), opt(&t.environment)
    );
    println!("output_dir:   {}", output_dir(t));
    println!("lib_dir_name: {}", lib_dir_name(t));
    let mut args = build_gn_args(src, t);
    if apple_shared_library(t) {
        args.push(format!("cronet_apple_exports=\"//{}/cronet_exports.txt\"", output_dir(t)));
    }
    println!("gn_args:      {}", args.join(" "));
}

// ---------------------------------------------------------------------------
// Project root + main
// ---------------------------------------------------------------------------

fn project_root() -> PathBuf {
    let cwd = env::current_dir().unwrap_or_else(|e| die(&format!("failed to get working directory: {e}")));
    let mut d = cwd.as_path();
    loop {
        if d.join("naiveproxy").is_dir() {
            return d.to_path_buf();
        }
        match d.parent() {
            Some(p) => d = p,
            None => break,
        }
    }
    cwd
}

fn expand_targets(target: &str) -> Vec<String> {
    if target == "all" {
        ALL_SPECS.iter().map(|s| s.to_string()).collect()
    } else if target.is_empty() {
        vec![String::new()]
    } else {
        target.split(',').map(|s| s.trim().to_string()).collect()
    }
}

fn main() {
    let raw: Vec<String> = env::args().skip(1).skip_while(|s| s == "--").collect();
    if raw.is_empty() {
        die("usage: build-cronet <build|package|download-toolchain|env|print-config> [--target LIST] [--libc glibc|musl] [--export]");
    }
    let cmd = raw[0].clone();

    let mut target = String::new();
    let mut libc = String::new();
    let mut export = false;
    let mut i = 1;
    while i < raw.len() {
        let a = &raw[i];
        if a == "--target" || a == "-t" {
            i += 1;
            target = raw.get(i).cloned().unwrap_or_default();
        } else if let Some(v) = a.strip_prefix("--target=") {
            target = v.to_string();
        } else if a == "--libc" {
            i += 1;
            libc = raw.get(i).cloned().unwrap_or_default();
        } else if let Some(v) = a.strip_prefix("--libc=") {
            libc = v.to_string();
        } else if a == "--export" {
            export = true;
        } else if !a.is_empty() {
            die(&format!("unknown argument: {a}"));
        }
        i += 1;
    }

    let root = project_root();
    let src = root.join("naiveproxy").join("src");
    let specs = expand_targets(&target);

    match cmd.as_str() {
        "build" => {
            for s in &specs {
                let t = resolve_target(s, &libc);
                log(&format!("Building {}...", format_target(&t)));
                compile_target(&src, &t);
            }
            log("Build complete!");
        }
        "package" => {
            copy_headers(&root, &src);
            for s in &specs {
                let t = resolve_target(s, &libc);
                package_target(&root, &src, &t);
            }
            log("Package complete!");
        }
        "download-toolchain" => {
            for s in &specs {
                let t = resolve_target(s, &libc);
                log(&format!("Downloading toolchain for {}...", format_target(&t)));
                run_get_clang(&src, &t);
            }
            log("Toolchain download complete!");
        }
        "env" => {
            if target.contains(',') {
                die("env requires exactly one target");
            }
            let t = resolve_target(&target, &libc);
            print_env(&src, &t, export);
        }
        "print-config" => {
            for s in &specs {
                let t = resolve_target(s, &libc);
                print_config(&src, &t);
            }
        }
        other => die(&format!("unknown command: {other}")),
    }
}
