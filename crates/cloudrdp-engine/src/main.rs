//! `cloudrdp-engine`: Native Linux Wayland + Vulkan Video RDP engine for CloudRDPApp.

mod h264;
mod rdp;
mod selftest;
mod vulkan;
mod wayland;

use std::process::ExitCode;

use crate::vulkan::device::VulkanContext;

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let args: Vec<String> = std::env::args().collect();

    if args.iter().any(|a| a == "--version" || a == "-version" || a == "/version") {
        println!("This is FreeRDP version {} (cloudrdp-engine)", rdp::freerdp_version());
        return ExitCode::SUCCESS;
    }

    if args.iter().any(|a| a == "--list-gpus") {
        match VulkanContext::list_gpus(false) {
            Ok(gpus) => {
                for g in gpus {
                    println!(
                        "[{}] {} ({}, API {}, H.264={}, H.265={}, AV1={}, inc_present={}, ext_mem_fd={})",
                        g.index,
                        g.name,
                        g.type_label(),
                        g.api_version_string(),
                        g.has_video_decode_h264,
                        g.has_video_decode_h265,
                        g.has_video_decode_av1,
                        g.has_incremental_present,
                        g.has_external_memory_fd,
                    );
                }
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("Failed to enumerate Vulkan GPUs: {e}");
                return ExitCode::FAILURE;
            }
        }
    }

    if args.iter().any(|a| a == "--self-test") {
        let gpu_idx = args
            .windows(2)
            .find(|w| w[0] == "--gpu")
            .and_then(|w| w[1].parse::<usize>().ok());
        match selftest::run_self_test(gpu_idx) {
            Ok(()) => {
                println!("cloudrdp-engine self-test: ALL CHECKS PASSED");
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("cloudrdp-engine self-test FAILED: {e}");
                return ExitCode::FAILURE;
            }
        }
    }

    if args.len() <= 1 || args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "cloudrdp-engine (powered by FreeRDP {})\n\
             Native Wayland + Vulkan RDP client for CloudRDPApp.\n\n\
             Usage:\n  \
               cloudrdp-engine --version\n  \
               cloudrdp-engine --list-gpus\n  \
               cloudrdp-engine --self-test [--gpu <index>]\n  \
               cloudrdp-engine <FreeRDP arguments | /args-from:fd:3>",
            rdp::freerdp_version()
        );
        return ExitCode::SUCCESS;
    }

    let code = if std::env::var("CLOUDRDP_HEADLESS").ok().as_deref() == Some("1") {
        run_headless_session(&args)
    } else {
        wayland::run_live_session(&args)
    };
    ExitCode::from((code & 0xFF) as u8)
}

fn run_headless_session(args: &[String]) -> i32 {
    let session = match rdp::RdpSession::start(args, 1024, 768, 100, &[]) {
        Ok(s) => s,
        Err(code) => return code,
    };
    let mut exit_code = 0i32;
    while let Ok(ev) = session.rx.recv() {
        if let rdp::RdpEvent::Disconnected { exit_code: code } = ev {
            exit_code = code;
            break;
        }
    }
    let stop = session.stop();
    if exit_code != 0 { exit_code } else { stop }
}
