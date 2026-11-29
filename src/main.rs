mod admission;
mod api;
mod chunking;
mod cli;
mod config;
mod error;
mod gpt;
mod guest;
mod host_capacity;
mod image;
mod image_store;
mod netns;
mod network;
mod snapshot;
mod ssh;
mod util;
mod vm;

use clap::Parser;
use cli::{Cli, Commands};
use config::Config;
use error::Result;
use log::{error, info};
use std::sync::Arc;

#[tokio::main]
async fn main() {
    // Only initialize logger if RUST_LOG is set to avoid polluting stderr in tests/json mode
    if std::env::var("RUST_LOG").is_ok() {
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    }

    if let Err(e) = run().await {
        // Only use logger if it was initialized, otherwise use eprintln
        if std::env::var("RUST_LOG").is_ok() {
            error!("{}", e);
        } else {
            eprintln!("Error: {}", e);
        }
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    let config = Config::new()?;

    info!("Meda - Cloud-Hypervisor VM Manager");
    info!("Working with VMs in: {}", config.vm_root.display());

    match cli.command {
        Commands::Create {
            name,
            user_data,
            force,
            memory,
            cpus,
            disk,
            device,
        } => {
            if force {
                if !cli.json {
                    info!("Force flag set, removing existing VM if present");
                }
                let vm_dir = config.vm_dir(&name);
                if vm_dir.exists() {
                    if vm::check_vm_running(&config, &name)? {
                        if !cli.json {
                            info!("Stopping existing VM: {}", name);
                        }
                        vm::stop(&config, &name, cli.json).await?;
                    }
                    if !cli.json {
                        info!("Deleting existing VM: {}", name);
                    }
                    vm::delete(&config, &name, cli.json).await?;
                }
            }
            let resources = vm::VmResources::from_config_with_overrides(
                &config,
                memory.as_deref(),
                cpus,
                disk.as_deref(),
                device,
            );
            vm::create(&config, &name, user_data.as_deref(), &resources, cli.json).await?;
        }
        Commands::List => {
            vm::list(&config, cli.json).await?;
        }
        Commands::Get { name } => {
            vm::get(&config, &name, cli.json).await?;
        }
        Commands::Ip { name } => {
            vm::ip(&config, &name, cli.json).await?;
        }
        Commands::Start { name } => {
            vm::start(&config, &name, cli.json).await?;
        }
        Commands::Stop { name } => {
            vm::stop(&config, &name, cli.json).await?;
        }
        Commands::Delete { name } => {
            vm::delete(&config, &name, cli.json).await?;
        }
        Commands::PortForward {
            name,
            host_port,
            guest_port,
        } => {
            let result = network::port_forward(&config, &name, host_port, guest_port).await;
            if cli.json {
                if result.is_ok() {
                    let json_result = vm::VmResult {
                        success: true,
                        message: format!("Port forwarding set up: {} -> {}", host_port, guest_port),
                    };
                    println!("{}", serde_json::to_string_pretty(&json_result)?);
                } else if let Err(e) = result {
                    let json_result = vm::VmResult {
                        success: false,
                        message: format!("Error: {}", e),
                    };
                    println!("{}", serde_json::to_string_pretty(&json_result)?);
                }
            } else {
                result?;
            }
        }
        Commands::Pull {
            image,
            registry,
            org,
        } => {
            image::pull(
                &config,
                &image,
                registry.as_deref(),
                org.as_deref(),
                cli.json,
            )
            .await?;
        }
        Commands::Push {
            name,
            image,
            registry,
            dry_run,
        } => {
            image::push(
                &config,
                &name,
                &image,
                registry.as_deref(),
                dry_run,
                cli.json,
            )
            .await?;
        }
        Commands::Images => {
            image::list(&config, cli.json).await?;
        }
        Commands::Rmi {
            image,
            registry,
            org,
            force,
        } => {
            image::remove(
                &config,
                &image,
                registry.as_deref(),
                org.as_deref(),
                force,
                cli.json,
            )
            .await?;
        }
        Commands::Prune { all, force } => {
            image::prune(&config, all, force, cli.json).await?;
        }
        Commands::CreateImage {
            name,
            tag,
            registry,
            org,
            from_vm,
            from_disk,
            os,
        } => {
            let default_registry = registry.as_deref().unwrap_or("ghcr.io");
            let default_org = org.as_deref().unwrap_or("cirunlabs");

            if let Some(disk) = from_disk {
                let image_ref = image::ImageRef {
                    registry: default_registry.to_string(),
                    org: default_org.to_string(),
                    name: name.clone(),
                    tag: tag.clone(),
                };
                image::create_from_disk(&config, &disk, os, &image_ref, cli.json).await?;
            } else if let Some(vm_name) = from_vm {
                image::create_from_vm(
                    &config,
                    &vm_name,
                    &name,
                    &tag,
                    default_registry,
                    default_org,
                    cli.json,
                )
                .await?;
            } else {
                image::create_base_image(
                    &config,
                    &name,
                    &tag,
                    default_registry,
                    default_org,
                    cli.json,
                )
                .await?;
            }
        }
        Commands::Run {
            image,
            name,
            registry,
            org,
            user_data,
            no_start,
            memory,
            cpus,
            disk,
            device,
            cold,
            disk_format,
            ssh,
        } => {
            let resources = vm::VmResources::from_config_with_overrides(
                &config,
                memory.as_deref(),
                cpus,
                disk.as_deref(),
                device,
            );
            let options = image::RunOptions {
                vm_name: name.as_deref(),
                registry: registry.as_deref(),
                org: org.as_deref(),
                user_data_path: user_data.as_deref(),
                no_start,
                resources,
                disk_format,
            };
            // `run_instant` allocates a timestamped VM name when
            // none is provided. With --ssh we need to know that
            // name *after* run returns (to feed to `ssh`), so run
            // the path in --json mode under the hood, parse the
            // result, and then exec ssh.
            if ssh {
                let json_out = image::run_instant_capture(&config, &image, options).await?;
                let host = json_out
                    .get("host")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| error::Error::Other("no host IP in run output".into()))?;
                let vm_name = json_out
                    .get("vm")
                    .and_then(|v| v.as_str())
                    .unwrap_or("<vm>");
                eprintln!("→ ssh cirun@{host}  (VM {vm_name}; keeps running after exit)");
                let status = std::process::Command::new("ssh")
                    .args([
                        "-i",
                        "/home/ubuntu/.meda/ssh/id_ed25519",
                        "-o",
                        "StrictHostKeyChecking=no",
                        "-o",
                        "UserKnownHostsFile=/dev/null",
                        "-o",
                        "ConnectTimeout=30",
                        &format!("cirun@{host}"),
                    ])
                    .status();
                match status {
                    Ok(s) if s.success() => {}
                    Ok(s) => std::process::exit(s.code().unwrap_or(1)),
                    Err(e) => return Err(error::Error::Other(format!("ssh failed: {e}"))),
                }
            } else if image::use_cold_boot(cold, no_start) {
                // --cold forces the legacy cold path; --no-start doesn't
                // make sense with the template/clone/restore flow, so
                // fall back to the legacy code there too.
                image::run_from_image(&config, &image, options, cli.json).await?;
            } else {
                image::run_instant(&config, &image, options, cli.json).await?;
            }
        }
        Commands::Serve { port, host } => {
            info!("Starting Meda API server on {}:{}", host, port);
            let config_arc = Arc::new(config);
            let app = api::create_router(config_arc, &host, port);

            let listener = tokio::net::TcpListener::bind(format!("{}:{}", host, port)).await?;
            info!("API server running on http://{}:{}", host, port);
            info!(
                "Swagger UI available at http://{}:{}/swagger-ui",
                host, port
            );
            info!(
                "OpenAPI spec available at http://{}:{}/api/v1/openapi.json",
                host, port
            );

            axum::serve(listener, app).await?;
        }
        Commands::Snapshot { name } => {
            snapshot::snapshot(&config, &name, cli.json).await?;
        }
        Commands::Restore { name } => {
            snapshot::restore(&config, &name, cli.json).await?;
        }
        Commands::Templates => {
            snapshot::templates(&config, cli.json)?;
        }
        Commands::Clone { template, new_name } => {
            snapshot::clone_template(&config, &template, &new_name, cli.json).await?;
        }
        Commands::Cleanup { dry_run } => {
            let cleaned_up = if dry_run {
                crate::network::find_orphaned_tap_devices(&config)
            } else {
                crate::network::cleanup_orphaned_tap_devices(&config).await?
            };

            if cleaned_up.is_empty() {
                info!("No orphaned TAP devices found");
            } else if dry_run {
                info!("Would clean up {} orphaned TAP devices:", cleaned_up.len());
                for tap_name in cleaned_up {
                    info!("  - {}", tap_name);
                }
            } else {
                info!("Cleaned up {} orphaned TAP devices:", cleaned_up.len());
                for tap_name in cleaned_up {
                    info!("  - Removed {}", tap_name);
                }
            }
        }
    }

    Ok(())
}
