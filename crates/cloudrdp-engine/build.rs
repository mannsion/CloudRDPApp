use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=shaders/avc444_compose.comp");
    println!("cargo:rerun-if-changed=csrc/rdp_bridge.h");
    println!("cargo:rerun-if-changed=csrc/rdp_bridge.c");
    println!("cargo:rerun-if-env-changed=CLOUDRDP_FREERDP_PREFIX");
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));

    // 1. Compile GLSL compute shader to SPIR-V with glslc (fallback glslangValidator).
    let shader_src = PathBuf::from("shaders/avc444_compose.comp");
    let shader_spv = out_dir.join("avc444_compose.spv");
    compile_shader(&shader_src, &shader_spv);

    // 2. Locate FreeRDP 3 + WinPR 3, preferring CloudRDPApp's private patched prefix.
    let bundled_prefix = env::var("CLOUDRDP_FREERDP_PREFIX").map(PathBuf::from).unwrap_or_else(|_| {
        let home = env::var("HOME").unwrap_or_else(|_| "/root".to_owned());
        PathBuf::from(home).join(".local/lib/cloudrdpapp/freerdp")
    });
    let bundled_pc = bundled_prefix.join("lib/pkgconfig");
    if bundled_pc.is_dir() {
        let existing = env::var("PKG_CONFIG_PATH").unwrap_or_default();
        let combined = if existing.is_empty() {
            bundled_pc.display().to_string()
        } else {
            format!("{}:{existing}", bundled_pc.display())
        };
        // SAFETY: build scripts are single-threaded.
        unsafe {
            env::set_var("PKG_CONFIG_PATH", &combined);
        }
    }

    let freerdp = pkg_config::Config::new()
        .atleast_version("3.0.0")
        .probe("freerdp3")
        .expect("freerdp3 pkg-config not found (run ./scripts/build-freerdp.sh)");
    let freerdp_client = pkg_config::Config::new()
        .atleast_version("3.0.0")
        .probe("freerdp-client3")
        .expect("freerdp-client3 pkg-config not found");
    let winpr = pkg_config::Config::new()
        .atleast_version("3.0.0")
        .probe("winpr3")
        .expect("winpr3 pkg-config not found");

    // 3. Compile our thin C11 FreeRDP3 bridge shim.
    let mut cc_build = cc::Build::new();
    cc_build
        .file("csrc/rdp_bridge.c")
        .include("csrc")
        .flag_if_supported("-std=gnu11")
        .flag_if_supported("-Wall")
        .flag_if_supported("-Wextra")
        .flag_if_supported("-Wno-unused-parameter")
        .flag_if_supported("-Wno-deprecated-declarations");

    for lib in [&freerdp, &freerdp_client, &winpr] {
        for inc in &lib.include_paths {
            cc_build.include(inc);
        }
        for (k, v) in &lib.defines {
            match v {
                Some(val) => cc_build.define(k, val.as_str()),
                None => cc_build.define(k, None),
            };
        }
    }
    cc_build.compile("cloudrdp_rdp_bridge");

    // 4. Add runtime RPATH so installed binary (~/.local/bin/cloudrdp-engine) and
    //    dev binaries find ~/.local/lib/cloudrdpapp/freerdp/lib automatically.
    println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN/../lib/cloudrdpapp/freerdp/lib");
    let bundled_lib = bundled_prefix.join("lib");
    if bundled_lib.is_dir() {
        println!("cargo:rustc-link-arg=-Wl,-rpath,{}", bundled_lib.display());
    }
}

fn compile_shader(src: &PathBuf, dst: &PathBuf) {
    let status = Command::new("glslc")
        .args(["--target-env=vulkan1.3", "-O", "-o"])
        .arg(dst)
        .arg(src)
        .status();

    match status {
        Ok(s) if s.success() => {}
        _ => {
            let fallback = Command::new("glslangValidator")
                .args(["-V", "--target-env", "vulkan1.3", "-o"])
                .arg(dst)
                .arg(src)
                .status()
                .expect("neither glslc nor glslangValidator found to compile Vulkan shaders");
            assert!(fallback.success(), "shader compilation failed for {}", src.display());
        }
    }

    // Validate generated SPIR-V if spirv-val is installed.
    if let Ok(val) = Command::new("spirv-val").args(["--target-env", "vulkan1.3"]).arg(dst).status() {
        assert!(val.success(), "spirv-val rejected {}", dst.display());
    }
}
