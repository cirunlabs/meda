use axum::{
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Json, Response},
};
use log::{error, info};

use super::{models::*, AppState};
use crate::admission::{self, AdmissionDenied, Committed, VmRequest};
use crate::{image, vm};

/// List all VMs
#[utoipa::path(
    get,
    path = "/api/v1/vms",
    responses(
        (status = 200, description = "List of VMs", body = VmListResponse),
        (status = 500, description = "Internal server error", body = ApiError)
    ),
    tag = "VMs"
)]
pub async fn list_vms(
    State(state): State<AppState>,
) -> Result<Json<VmListResponse>, (StatusCode, Json<ApiError>)> {
    match vm::list(&state.config, true).await {
        Ok(_) => {
            // Since vm::list prints JSON, we need to capture it differently
            // For now, let's implement a direct approach
            match get_vm_list(&state.config).await {
                Ok(vms) => Ok(Json(VmListResponse {
                    count: vms.len(),
                    vms,
                })),
                Err(e) => {
                    error!("Failed to list VMs: {}", e);
                    Err((
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(ApiError {
                            error: "Failed to list VMs".to_string(),
                            code: "VM_LIST_ERROR".to_string(),
                            details: Some(serde_json::json!({"message": e.to_string()})),
                        }),
                    ))
                }
            }
        }
        Err(e) => {
            error!("Failed to list VMs: {}", e);
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiError {
                    error: "Failed to list VMs".to_string(),
                    code: "VM_LIST_ERROR".to_string(),
                    details: Some(serde_json::json!({"message": e.to_string()})),
                }),
            ))
        }
    }
}

/// Create a new VM
#[utoipa::path(
    post,
    path = "/api/v1/vms",
    request_body = VmCreateRequest,
    responses(
        (status = 201, description = "VM created successfully", body = VmResponse),
        (status = 400, description = "Bad request", body = ApiError),
        (status = 409, description = "VM already exists", body = ApiError),
        (status = 500, description = "Internal server error", body = ApiError)
    ),
    tag = "VMs"
)]
pub async fn create_vm(
    State(state): State<AppState>,
    Json(request): Json<VmCreateRequest>,
) -> Result<Json<VmResponse>, (StatusCode, Json<ApiError>)> {
    info!("Creating VM: {}", request.name);

    // Handle force delete if VM exists
    if request.force {
        let vm_dir = state.config.vm_dir(&request.name);
        if vm_dir.exists() {
            if vm::check_vm_running(&state.config, &request.name).unwrap_or(false) {
                if let Err(e) = vm::stop(&state.config, &request.name, true).await {
                    error!("Failed to stop existing VM: {}", e);
                    return Err((
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(ApiError {
                            error: "Failed to stop existing VM".to_string(),
                            code: "VM_STOP_ERROR".to_string(),
                            details: Some(serde_json::json!({"message": e.to_string()})),
                        }),
                    ));
                }
            }
            if let Err(e) = vm::delete(&state.config, &request.name, true).await {
                error!("Failed to delete existing VM: {}", e);
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ApiError {
                        error: "Failed to delete existing VM".to_string(),
                        code: "VM_DELETE_ERROR".to_string(),
                        details: Some(serde_json::json!({"message": e.to_string()})),
                    }),
                ));
            }
        }
    }

    // Create VmResources from request
    let resources = vm::VmResources::from_config_with_overrides(
        &state.config,
        request.memory.as_deref(),
        request.cpus,
        request.disk.as_deref(),
        request.devices,
    );

    match vm::create(
        &state.config,
        &request.name,
        request.user_data.as_deref(),
        &resources,
        true,
    )
    .await
    {
        Ok(_) => {
            info!("Successfully created VM: {}", request.name);
            Ok(Json(VmResponse {
                success: true,
                message: format!("Successfully created VM: {}", request.name),
                vm: None,
            }))
        }
        Err(e) => {
            error!("Failed to create VM: {}", e);
            let status_code = if e.to_string().contains("already exists") {
                StatusCode::CONFLICT
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };

            Err((
                status_code,
                Json(ApiError {
                    error: "Failed to create VM".to_string(),
                    code: "VM_CREATE_ERROR".to_string(),
                    details: Some(serde_json::json!({"message": e.to_string()})),
                }),
            ))
        }
    }
}

/// Get VM details
#[utoipa::path(
    get,
    path = "/api/v1/vms/{name}",
    params(
        ("name" = String, Path, description = "VM name")
    ),
    responses(
        (status = 200, description = "VM details", body = VmDetailResponse),
        (status = 404, description = "VM not found", body = ApiError),
        (status = 500, description = "Internal server error", body = ApiError)
    ),
    tag = "VMs"
)]
pub async fn get_vm(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Json<VmDetailResponse>, (StatusCode, Json<ApiError>)> {
    match vm::get(&state.config, &name, true).await {
        Ok(_) => {
            // We need to get the VM details differently since get() prints JSON
            match get_vm_details(&state.config, &name).await {
                Ok(vm_detail) => Ok(Json(vm_detail)),
                Err(e) => {
                    error!("Failed to get VM details: {}", e);
                    Err((
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(ApiError {
                            error: "Failed to get VM details".to_string(),
                            code: "VM_GET_ERROR".to_string(),
                            details: Some(serde_json::json!({"message": e.to_string()})),
                        }),
                    ))
                }
            }
        }
        Err(e) => {
            error!("Failed to get VM: {}", e);
            let status_code = if e.to_string().contains("not found") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };

            Err((
                status_code,
                Json(ApiError {
                    error: "Failed to get VM".to_string(),
                    code: "VM_NOT_FOUND".to_string(),
                    details: Some(serde_json::json!({"message": e.to_string()})),
                }),
            ))
        }
    }
}

/// Delete a VM
#[utoipa::path(
    delete,
    path = "/api/v1/vms/{name}",
    params(
        ("name" = String, Path, description = "VM name")
    ),
    responses(
        (status = 200, description = "VM deleted successfully", body = VmResponse),
        (status = 404, description = "VM not found", body = ApiError),
        (status = 500, description = "Internal server error", body = ApiError)
    ),
    tag = "VMs"
)]
pub async fn delete_vm(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Json<VmResponse>, (StatusCode, Json<ApiError>)> {
    match vm::delete(&state.config, &name, true).await {
        Ok(_) => {
            info!("Successfully deleted VM: {}", name);
            Ok(Json(VmResponse {
                success: true,
                message: format!("Successfully deleted VM: {}", name),
                vm: None,
            }))
        }
        Err(e) => {
            error!("Failed to delete VM: {}", e);
            let status_code = if e.to_string().contains("not found") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };

            Err((
                status_code,
                Json(ApiError {
                    error: "Failed to delete VM".to_string(),
                    code: "VM_DELETE_ERROR".to_string(),
                    details: Some(serde_json::json!({"message": e.to_string()})),
                }),
            ))
        }
    }
}

/// Start a VM
#[utoipa::path(
    post,
    path = "/api/v1/vms/{name}/start",
    params(
        ("name" = String, Path, description = "VM name")
    ),
    responses(
        (status = 200, description = "VM started successfully", body = VmResponse),
        (status = 404, description = "VM not found", body = ApiError),
        (status = 409, description = "VM already running", body = ApiError),
        (status = 500, description = "Internal server error", body = ApiError)
    ),
    tag = "VMs"
)]
pub async fn start_vm(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Json<VmResponse>, (StatusCode, Json<ApiError>)> {
    match vm::start(&state.config, &name, true).await {
        Ok(_) => {
            info!("Successfully started VM: {}", name);
            Ok(Json(VmResponse {
                success: true,
                message: format!("Successfully started VM: {}", name),
                vm: None,
            }))
        }
        Err(e) => {
            error!("Failed to start VM: {}", e);
            let status_code = if e.to_string().contains("not found") {
                StatusCode::NOT_FOUND
            } else if e.to_string().contains("already running") {
                StatusCode::CONFLICT
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };

            Err((
                status_code,
                Json(ApiError {
                    error: "Failed to start VM".to_string(),
                    code: "VM_START_ERROR".to_string(),
                    details: Some(serde_json::json!({"message": e.to_string()})),
                }),
            ))
        }
    }
}

/// Stop a VM
#[utoipa::path(
    post,
    path = "/api/v1/vms/{name}/stop",
    params(
        ("name" = String, Path, description = "VM name")
    ),
    responses(
        (status = 200, description = "VM stopped successfully", body = VmResponse),
        (status = 404, description = "VM not found", body = ApiError),
        (status = 409, description = "VM not running", body = ApiError),
        (status = 500, description = "Internal server error", body = ApiError)
    ),
    tag = "VMs"
)]
pub async fn stop_vm(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Json<VmResponse>, (StatusCode, Json<ApiError>)> {
    match vm::stop(&state.config, &name, true).await {
        Ok(_) => {
            info!("Successfully stopped VM: {}", name);
            Ok(Json(VmResponse {
                success: true,
                message: format!("Successfully stopped VM: {}", name),
                vm: None,
            }))
        }
        Err(e) => {
            error!("Failed to stop VM: {}", e);
            let status_code = if e.to_string().contains("not found") {
                StatusCode::NOT_FOUND
            } else if e.to_string().contains("not running") {
                StatusCode::CONFLICT
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };

            Err((
                status_code,
                Json(ApiError {
                    error: "Failed to stop VM".to_string(),
                    code: "VM_STOP_ERROR".to_string(),
                    details: Some(serde_json::json!({"message": e.to_string()})),
                }),
            ))
        }
    }
}

/// Get VM IP address
#[utoipa::path(
    get,
    path = "/api/v1/vms/{name}/ip",
    params(
        ("name" = String, Path, description = "VM name")
    ),
    responses(
        (status = 200, description = "VM IP address", body = serde_json::Value),
        (status = 404, description = "VM not found", body = ApiError),
        (status = 500, description = "Internal server error", body = ApiError)
    ),
    tag = "VMs"
)]
pub async fn get_vm_ip(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ApiError>)> {
    match vm::ip(&state.config, &name, true).await {
        Ok(_) => {
            // Get IP directly — must mirror `meda ip`'s priority chain
            // (netns IP first) so REST clients get a host-routable IP.
            match vm::get_routable_ip(&state.config, &name) {
                Ok(ip) => Ok(Json(serde_json::json!({"vm": name, "ip": ip}))),
                Err(e) => {
                    error!("Failed to get VM IP: {}", e);
                    Err((
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(ApiError {
                            error: "Failed to get VM IP".to_string(),
                            code: "VM_IP_ERROR".to_string(),
                            details: Some(serde_json::json!({"message": e.to_string()})),
                        }),
                    ))
                }
            }
        }
        Err(e) => {
            error!("Failed to get VM IP: {}", e);
            let status_code = if e.to_string().contains("not found") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };

            Err((
                status_code,
                Json(ApiError {
                    error: "Failed to get VM IP".to_string(),
                    code: "VM_IP_ERROR".to_string(),
                    details: Some(serde_json::json!({"message": e.to_string()})),
                }),
            ))
        }
    }
}

/// Set up port forwarding for a VM
#[utoipa::path(
    post,
    path = "/api/v1/vms/{name}/port-forward",
    params(
        ("name" = String, Path, description = "VM name")
    ),
    request_body = PortForwardRequest,
    responses(
        (status = 200, description = "Port forwarding set up successfully", body = VmResponse),
        (status = 404, description = "VM not found", body = ApiError),
        (status = 500, description = "Internal server error", body = ApiError)
    ),
    tag = "VMs"
)]
pub async fn port_forward(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Json(request): Json<PortForwardRequest>,
) -> Result<Json<VmResponse>, (StatusCode, Json<ApiError>)> {
    match crate::network::port_forward(&state.config, &name, request.host_port, request.guest_port)
        .await
    {
        Ok(_) => {
            info!("Successfully set up port forwarding for VM: {}", name);
            Ok(Json(VmResponse {
                success: true,
                message: format!(
                    "Port forwarding set up: {} -> {}",
                    request.host_port, request.guest_port
                ),
                vm: None,
            }))
        }
        Err(e) => {
            error!("Failed to set up port forwarding: {}", e);
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiError {
                    error: "Failed to set up port forwarding".to_string(),
                    code: "PORT_FORWARD_ERROR".to_string(),
                    details: Some(serde_json::json!({"message": e.to_string()})),
                }),
            ))
        }
    }
}

// Image management endpoints will be implemented next...

/// List all images
#[utoipa::path(
    get,
    path = "/api/v1/images",
    responses(
        (status = 200, description = "List of images", body = ImageListResponse),
        (status = 500, description = "Internal server error", body = ApiError)
    ),
    tag = "Images"
)]
pub async fn list_images(
    State(state): State<AppState>,
) -> Result<Json<ImageListResponse>, (StatusCode, Json<ApiError>)> {
    match image::collect_images(&state.config) {
        Ok(images) => {
            let images: Vec<_> = images.into_iter().map(Into::into).collect();
            Ok(Json(ImageListResponse {
                count: images.len(),
                images,
            }))
        }
        Err(e) => {
            error!("Failed to list images: {}", e);
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiError {
                    error: "Failed to list images".to_string(),
                    code: "IMAGE_LIST_ERROR".to_string(),
                    details: Some(serde_json::json!({"message": e.to_string()})),
                }),
            ))
        }
    }
}

/// Create a new image
#[utoipa::path(
    post,
    path = "/api/v1/images",
    request_body = ImageCreateRequest,
    responses(
        (status = 201, description = "Image created successfully", body = VmResponse),
        (status = 400, description = "Bad request", body = ApiError),
        (status = 500, description = "Internal server error", body = ApiError)
    ),
    tag = "Images"
)]
pub async fn create_image(
    State(state): State<AppState>,
    Json(request): Json<ImageCreateRequest>,
) -> Result<Json<VmResponse>, (StatusCode, Json<ApiError>)> {
    let default_registry = request.registry.as_deref().unwrap_or("ghcr.io");
    let default_org = request.org.as_deref().unwrap_or("cirunlabs");

    let result = if let Some(vm_name) = request.from_vm {
        image::create_from_vm(
            &state.config,
            &vm_name,
            &request.name,
            &request.tag,
            default_registry,
            default_org,
            true,
        )
        .await
    } else {
        image::create_base_image(
            &state.config,
            &request.name,
            &request.tag,
            default_registry,
            default_org,
            true,
        )
        .await
    };

    match result {
        Ok(_) => {
            info!(
                "Successfully created image: {}:{}",
                request.name, request.tag
            );
            Ok(Json(VmResponse {
                success: true,
                message: format!(
                    "Successfully created image: {}:{}",
                    request.name, request.tag
                ),
                vm: None,
            }))
        }
        Err(e) => {
            error!("Failed to create image: {}", e);
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiError {
                    error: "Failed to create image".to_string(),
                    code: "IMAGE_CREATE_ERROR".to_string(),
                    details: Some(serde_json::json!({"message": e.to_string()})),
                }),
            ))
        }
    }
}

/// Remove an image
#[utoipa::path(
    delete,
    path = "/api/v1/images/{image}",
    params(
        ("image" = String, Path, description = "Image name and tag")
    ),
    responses(
        (status = 200, description = "Image removed successfully", body = VmResponse),
        (status = 404, description = "Image not found", body = ApiError),
        (status = 500, description = "Internal server error", body = ApiError)
    ),
    tag = "Images"
)]
pub async fn remove_image(
    State(state): State<AppState>,
    Path(image_name): Path<String>,
) -> Result<Json<VmResponse>, (StatusCode, Json<ApiError>)> {
    match image::remove(&state.config, &image_name, None, None, true, true).await {
        Ok(_) => {
            info!("Successfully removed image: {}", image_name);
            Ok(Json(VmResponse {
                success: true,
                message: format!("Successfully removed image: {}", image_name),
                vm: None,
            }))
        }
        Err(e) => {
            error!("Failed to remove image: {}", e);
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiError {
                    error: "Failed to remove image".to_string(),
                    code: "IMAGE_REMOVE_ERROR".to_string(),
                    details: Some(serde_json::json!({"message": e.to_string()})),
                }),
            ))
        }
    }
}

/// Pull an image from registry
#[utoipa::path(
    post,
    path = "/api/v1/images/pull",
    request_body = ImagePullRequest,
    responses(
        (status = 200, description = "Image pulled successfully", body = VmResponse),
        (status = 400, description = "Bad request", body = ApiError),
        (status = 500, description = "Internal server error", body = ApiError)
    ),
    tag = "Images"
)]
pub async fn pull_image(
    State(state): State<AppState>,
    Json(request): Json<ImagePullRequest>,
) -> Result<Json<VmResponse>, (StatusCode, Json<ApiError>)> {
    match image::pull(
        &state.config,
        &request.image,
        request.registry.as_deref(),
        request.org.as_deref(),
        true,
    )
    .await
    {
        Ok(_) => {
            info!("Successfully pulled image: {}", request.image);
            Ok(Json(VmResponse {
                success: true,
                message: format!("Successfully pulled image: {}", request.image),
                vm: None,
            }))
        }
        Err(e) => {
            error!("Failed to pull image: {}", e);
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiError {
                    error: "Failed to pull image".to_string(),
                    code: "IMAGE_PULL_ERROR".to_string(),
                    details: Some(serde_json::json!({"message": e.to_string()})),
                }),
            ))
        }
    }
}

/// Push an image to registry
#[utoipa::path(
    post,
    path = "/api/v1/images/push",
    request_body = ImagePushRequest,
    responses(
        (status = 200, description = "Image pushed successfully", body = VmResponse),
        (status = 400, description = "Bad request", body = ApiError),
        (status = 500, description = "Internal server error", body = ApiError)
    ),
    tag = "Images"
)]
pub async fn push_image(
    State(state): State<AppState>,
    Json(request): Json<ImagePushRequest>,
) -> Result<Json<VmResponse>, (StatusCode, Json<ApiError>)> {
    match image::push(
        &state.config,
        &request.name,
        &request.image,
        request.registry.as_deref(),
        request.dry_run,
        true,
    )
    .await
    {
        Ok(_) => {
            info!("Successfully pushed image: {}", request.image);
            Ok(Json(VmResponse {
                success: true,
                message: format!("Successfully pushed image: {}", request.image),
                vm: None,
            }))
        }
        Err(e) => {
            error!("Failed to push image: {}", e);
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiError {
                    error: "Failed to push image".to_string(),
                    code: "IMAGE_PUSH_ERROR".to_string(),
                    details: Some(serde_json::json!({"message": e.to_string()})),
                }),
            ))
        }
    }
}

/// Prune unused images
#[utoipa::path(
    post,
    path = "/api/v1/images/prune",
    request_body = ImagePruneRequest,
    responses(
        (status = 200, description = "Images pruned successfully", body = VmResponse),
        (status = 500, description = "Internal server error", body = ApiError)
    ),
    tag = "Images"
)]
pub async fn prune_images(
    State(state): State<AppState>,
    Json(request): Json<ImagePruneRequest>,
) -> Result<Json<VmResponse>, (StatusCode, Json<ApiError>)> {
    match image::prune(&state.config, request.all, request.force, true).await {
        Ok(_) => {
            info!("Successfully pruned images");
            Ok(Json(VmResponse {
                success: true,
                message: "Successfully pruned images".to_string(),
                vm: None,
            }))
        }
        Err(e) => {
            error!("Failed to prune images: {}", e);
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiError {
                    error: "Failed to prune images".to_string(),
                    code: "IMAGE_PRUNE_ERROR".to_string(),
                    details: Some(serde_json::json!({"message": e.to_string()})),
                }),
            ))
        }
    }
}

/// Run VM from image
#[utoipa::path(
    post,
    path = "/api/v1/images/run",
    request_body = ImageRunRequest,
    responses(
        (status = 201, description = "VM created and optionally started from image", body = VmResponse),
        (status = 400, description = "Bad request", body = ApiError),
        (status = 500, description = "Internal server error", body = ApiError)
    ),
    tag = "Images"
)]
pub async fn run_from_image(
    State(state): State<AppState>,
    Json(request): Json<ImageRunRequest>,
) -> Response {
    let resources = vm::VmResources::from_config_with_overrides(
        &state.config,
        request.memory.as_deref(),
        request.cpus,
        request.disk.as_deref(),
        request.devices.clone(),
    );

    // Admission control: strict no-overcommit. If the host can't take
    // another VM of this size we return 503 + Retry-After instead of
    // spawning and letting the kernel OOM-killer fire. (2026-05-16: a
    // 50-job burst killed the user's systemd session along with the
    // VMs — this is the safety belt.)
    let req = VmRequest {
        mem_gb: admission::parse_size_gb(&resources.memory),
        cpu: resources.cpus as u32,
        disk_gb: admission::parse_size_gb(&resources.disk_size),
    };
    let committed = match current_committed(&state.config).await {
        Ok(c) => c,
        Err(e) => {
            error!("Failed to read committed resources: {e}");
            return api_error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to read committed resources",
                "ADMISSION_PROBE_ERROR",
                Some(serde_json::json!({"message": e.to_string()})),
            );
        }
    };
    // Atomic try_reserve sees other concurrent handlers' in-flight
    // reservations even when their VM dirs aren't on disk yet — the
    // earlier `can_admit(..., &committed)` form was racy under burst
    // load (10 simultaneous handlers all read committed=0, all admitted,
    // host OOMed). Reservation is an RAII guard; we keep it alive until
    // the spawn returns. On success the VM dir is on disk by then and
    // the next handler picks it up via `current_committed`; on failure
    // the reservation drops + slot is freed immediately. Either way no
    // counter slot leaks.
    // MemAvailable is read only when the operator chose to account by it.
    let host_mem_available = match state.admission.policy.memory {
        admission::MemoryAccounting::Available => crate::host_capacity::mem_available_gb(),
        admission::MemoryAccounting::Declared => None,
    };
    let reservation =
        match state
            .admission
            .try_reserve_with_host(&req, &committed, host_mem_available)
        {
            Ok(r) => r,
            Err(denied) => {
                log::warn!("admission denied: {}", denied.message());
                return admission_denied_response(&denied);
            }
        };

    let options = image::RunOptions {
        vm_name: request.name.as_deref(),
        registry: request.registry.as_deref(),
        org: request.org.as_deref(),
        user_data_path: request.user_data.as_deref(),
        no_start: request.no_start,
        resources,
        disk_format: crate::util::DiskFormat::default(),
        windows_autologon: false,
    };

    // The CLI's `meda run` defaults to the snapshot/restore fast path
    // (~120ms return, ~1.3s sshd) and only falls back to cold-boot
    // cloud-init for `--cold` or `--no-start`. Mirror that here so API
    // consumers get the same speed without an extra endpoint.
    let result = if image::use_cold_boot(request.cold, request.no_start) {
        image::run_from_image(&state.config, &request.image, options, true)
            .await
            .map(|_| serde_json::Value::Null)
    } else {
        image::run_instant_capture(&state.config, &request.image, options).await
    };
    // Keep the reservation alive until we've decided whether the spawn
    // succeeded (VM dir on disk → next current_committed sees it) or
    // failed (no on-disk record → drop releases the slot). Explicit
    // `drop` here to make the lifetime obvious to readers; without it
    // the guard is held until end-of-function which works but is murky.
    drop(reservation);

    match result {
        Ok(summary) => {
            let action = if request.no_start {
                "created"
            } else {
                "created and started"
            };
            info!("Successfully {} VM from image: {}", action, request.image);
            Json(VmResponse {
                success: true,
                message: format!("Successfully {} VM from image: {}", action, request.image),
                vm: vm_info_from_run_summary(&summary),
            })
            .into_response()
        }
        Err(e) => {
            error!("Failed to run VM from image: {}", e);
            api_error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to run VM from image",
                "IMAGE_RUN_ERROR",
                Some(serde_json::json!({"message": e.to_string()})),
            )
        }
    }
}

fn api_error_response(
    status: StatusCode,
    error: &str,
    code: &str,
    details: Option<serde_json::Value>,
) -> Response {
    (
        status,
        Json(ApiError {
            error: error.to_string(),
            code: code.to_string(),
            details,
        }),
    )
        .into_response()
}

/// Build a 503 response for an admission denial, including a
/// `Retry-After: 10` header so polite clients can back off rather than
/// hammer the host. The body uses the existing `ApiError` shape so
/// callers don't need a special branch for this status code.
fn admission_denied_response(denied: &AdmissionDenied) -> Response {
    let body = Json(ApiError {
        error: denied.message(),
        code: denied.code().to_string(),
        details: None,
    });
    let mut headers = HeaderMap::new();
    headers.insert("Retry-After", HeaderValue::from_static("10"));
    (StatusCode::SERVICE_UNAVAILABLE, headers, body).into_response()
}

/// Sum mem / cpu / disk across meda's live state for the admission
/// check. Mem + CPU count only RUNNING VMs (templates are stopped and
/// don't pressure host RAM). Disk counts everything on-disk — qcow2
/// overlays grow until deletion, even stopped VMs occupy real bytes.
async fn current_committed(config: &crate::config::Config) -> crate::error::Result<Committed> {
    let vms = get_vm_list(config).await?;
    let mut c = Committed::default();
    for v in vms {
        let mem_gb = admission::parse_size_gb(&v.memory);
        let disk_gb = admission::parse_size_gb(&v.disk);
        let cpu: u32 = v.vcpus.trim().parse().unwrap_or(0);
        c.disk_gb = c.disk_gb.saturating_add(disk_gb);
        if v.state == "running" {
            c.mem_gb = c.mem_gb.saturating_add(mem_gb);
            c.cpu = c.cpu.saturating_add(cpu);
        }
    }
    Ok(c)
}

/// `GET /api/v1/capacity` — what's the host's admission budget vs.
/// what's currently in use? Callers (cirun-agent, dashboards) use this
/// to decide whether to attempt a `POST /images/run` or back off.
#[utoipa::path(
    get,
    path = "/api/v1/capacity",
    responses(
        (status = 200, description = "Current host capacity", body = serde_json::Value),
        (status = 500, description = "Internal server error", body = ApiError)
    ),
    tag = "System"
)]
pub async fn get_capacity(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ApiError>)> {
    let committed = current_committed(&state.config).await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiError {
                error: "Failed to read committed resources".to_string(),
                code: "CAPACITY_PROBE_ERROR".to_string(),
                details: Some(serde_json::json!({"message": e.to_string()})),
            }),
        )
    })?;
    let b = &state.admission.budget;
    // `committed` from disk + the admission's in-flight reservations
    // gives the actual capacity picture. Without summing in-flight,
    // the capacity endpoint would lie during burst load (showing
    // free slots that are about to be filled by spawns still inside
    // their reservation window).
    let in_flight = state.admission.in_flight();
    let effective_committed = Committed {
        mem_gb: committed.mem_gb.saturating_add(in_flight.mem_gb),
        cpu: committed.cpu.saturating_add(in_flight.cpu),
        disk_gb: committed.disk_gb.saturating_add(in_flight.disk_gb),
    };
    Ok(Json(serde_json::json!({
        "total": {
            "mem_gb": b.total_mem_gb,
            "cpu":    b.total_cpu,
            "disk_gb": b.total_disk_gb,
        },
        "reserve": {
            "mem_gb": b.reserve_mem_gb,
            "cpu":    b.reserve_cpu,
            "disk_gb": b.reserve_disk_gb,
        },
        "committed": {
            "mem_gb": effective_committed.mem_gb,
            "cpu":    effective_committed.cpu,
            "disk_gb": effective_committed.disk_gb,
        },
        "in_flight": {
            "mem_gb": in_flight.mem_gb,
            "cpu":    in_flight.cpu,
            "disk_gb": in_flight.disk_gb,
        },
        "available": {
            "mem_gb": b.mem_available_gb(effective_committed.mem_gb),
            "cpu":    b.cpu_available(effective_committed.cpu),
            "disk_gb": b.disk_available_gb(effective_committed.disk_gb),
        }
    })))
}

/// Extract the {vm, host} portion of a `run_instant_capture` summary
/// into the API's `VmInfo` shape so HTTP callers get the routable IP
/// without a follow-up `GET /vms/{name}`. Returns `None` for the
/// cold-boot path (which returns `Value::Null`) and for any summary
/// that lacks the required fields — callers fall back to the existing
/// detail endpoint in that case.
fn vm_info_from_run_summary(summary: &serde_json::Value) -> Option<VmInfo> {
    let name = summary.get("vm")?.as_str()?.to_string();
    let ip = summary.get("host")?.as_str()?.to_string();
    Some(VmInfo {
        name,
        state: "running".to_string(),
        ip,
        vcpus: String::new(),
        memory: String::new(),
        disk: String::new(),
        devices: Vec::new(),
        created: String::new(),
    })
}

/// Health check endpoint
#[utoipa::path(
    get,
    path = "/api/v1/health",
    responses(
        (status = 200, description = "Service health status", body = HealthResponse)
    ),
    tag = "System"
)]
pub async fn health_check() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "healthy".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        timestamp: chrono::Utc::now(),
    })
}

// Helper functions to get data without JSON printing
async fn get_vm_list(config: &crate::config::Config) -> crate::error::Result<Vec<VmInfo>> {
    use std::fs;

    config.ensure_dirs()?;

    if !config.vm_root.exists() {
        return Ok(vec![]);
    }

    let mut vms = Vec::new();

    for entry in fs::read_dir(&config.vm_root)? {
        let entry = entry?;
        let path = entry.path();

        if path.is_dir() {
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            let state = if vm::check_vm_running(config, &name)? {
                "running".to_string()
            } else {
                "stopped".to_string()
            };

            // Use the same priority as `meda list`/`meda ip`: prefer
            // the host-routable netns IP, fall back to the legacy baked
            // guest IP. cirun-agent (and any other API consumer) needs
            // an IP it can SSH to from the host — the baked guest IP
            // is reachable only from inside the VM's netns.
            let ip = vm::get_routable_ip(config, &name).unwrap_or_else(|_| "N/A".to_string());

            // Read stored resource information or fall back to defaults
            let vm_dir = config.vm_dir(&name);
            let vcpus = fs::read_to_string(vm_dir.join("cpus"))
                .unwrap_or_else(|_| config.cpus.to_string())
                .trim()
                .to_string();
            let memory = fs::read_to_string(vm_dir.join("memory"))
                .unwrap_or_else(|_| config.mem.clone())
                .trim()
                .to_string();
            let disk = fs::read_to_string(vm_dir.join("disk_size"))
                .unwrap_or_else(|_| config.disk_size.clone())
                .trim()
                .to_string();
            let devices = fs::read_to_string(vm_dir.join("devices"))
                .map(|c| {
                    c.lines()
                        .filter(|l| !l.is_empty())
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();

            // Get creation time from directory metadata
            let created = match fs::metadata(&path) {
                Ok(metadata) => {
                    if let Ok(created_time) = metadata.created() {
                        if let Ok(since_epoch) = created_time.duration_since(std::time::UNIX_EPOCH)
                        {
                            crate::util::format_timestamp(since_epoch.as_secs())
                        } else {
                            "unknown".to_string()
                        }
                    } else {
                        "unknown".to_string()
                    }
                }
                Err(_) => "unknown".to_string(),
            };

            vms.push(VmInfo {
                name,
                state,
                ip,
                vcpus,
                memory,
                disk,
                devices,
                created,
            });
        }
    }

    Ok(vms)
}

async fn get_vm_details(
    config: &crate::config::Config,
    name: &str,
) -> crate::error::Result<VmDetailResponse> {
    let vm_dir = config.vm_dir(name);

    if !vm_dir.exists() {
        return Err(crate::error::Error::VmNotFound(name.to_string()));
    }

    let state = if vm::check_vm_running(config, name)? {
        "running".to_string()
    } else {
        "stopped".to_string()
    };

    let ip = vm::get_routable_ip(config, name).ok();

    // Collect additional details
    let mut details = serde_json::Map::new();

    // Add network info
    if let Ok(subnet) = std::fs::read_to_string(vm_dir.join("subnet")) {
        details.insert(
            "subnet".to_string(),
            serde_json::Value::String(subnet.trim().to_string()),
        );
    }

    if let Ok(mac) = std::fs::read_to_string(vm_dir.join("mac")) {
        details.insert(
            "mac".to_string(),
            serde_json::Value::String(mac.trim().to_string()),
        );
    }

    if let Ok(tap) = std::fs::read_to_string(vm_dir.join("tapdev")) {
        details.insert(
            "tap_device".to_string(),
            serde_json::Value::String(tap.trim().to_string()),
        );
    }

    // Add VM resource info
    let memory = std::fs::read_to_string(vm_dir.join("memory"))
        .unwrap_or_else(|_| config.mem.clone())
        .trim()
        .to_string();
    let disk_size = std::fs::read_to_string(vm_dir.join("disk_size"))
        .unwrap_or_else(|_| config.disk_size.clone())
        .trim()
        .to_string();

    details.insert("memory".to_string(), serde_json::Value::String(memory));
    details.insert(
        "disk_size".to_string(),
        serde_json::Value::String(disk_size),
    );

    // Add VM directory path
    details.insert(
        "vm_dir".to_string(),
        serde_json::Value::String(vm_dir.to_string_lossy().to_string()),
    );

    Ok(VmDetailResponse {
        name: name.to_string(),
        state,
        ip,
        details: Some(serde_json::Value::Object(details)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn images_endpoint_lists_store_images_with_their_os() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut config = crate::config::Config::new().unwrap();
        config.asset_dir = tmp.path().join("assets");
        config.vm_root = tmp.path().join("vms");
        let disk = tmp.path().join("win.raw");
        std::fs::write(&disk, b"windows disk").unwrap();
        let image_ref = image::ImageRef {
            registry: "ghcr.io".to_string(),
            org: "example".to_string(),
            name: "win".to_string(),
            tag: "latest".to_string(),
        };
        image::create_from_disk(
            &config,
            &disk,
            crate::guest::GuestOs::Windows,
            &image_ref,
            true,
        )
        .await
        .unwrap();
        let state = AppState {
            config: std::sync::Arc::new(config),
            admission: crate::admission::Admission::new(crate::admission::Budget::new(8, 4, 100)),
        };

        let Json(list) = list_images(State(state)).await.unwrap();

        assert_eq!(list.count, 1);
        let img = &list.images[0];
        assert_eq!((img.name.as_str(), img.tag.as_str()), ("win", "latest"));
        assert_eq!(img.os, "windows");
        assert_eq!(img.org, "example");
    }

    #[test]
    fn vm_info_from_summary_extracts_name_and_host() {
        let summary = serde_json::json!({
            "vm": "ubuntu-1234",
            "host": "10.99.7.2",
            "ssh": "cirun@10.99.7.2",
            "port": 22,
        });
        let info = vm_info_from_run_summary(&summary).expect("expected Some");
        assert_eq!(info.name, "ubuntu-1234");
        assert_eq!(info.ip, "10.99.7.2");
        assert_eq!(info.state, "running");
    }

    #[test]
    fn vm_info_from_summary_returns_none_for_cold_path_null() {
        // run_from_image's success arm is mapped to Value::Null — the
        // cold path doesn't expose a host IP synchronously, so callers
        // fall back to `GET /vms/{name}` exactly as before.
        assert!(vm_info_from_run_summary(&serde_json::Value::Null).is_none());
    }

    #[test]
    fn vm_info_from_summary_returns_none_when_fields_missing() {
        // Defensive: a future change to run_instant_capture's output
        // shape that drops `vm` or `host` should not produce a VmInfo
        // with empty strings — better to omit and let detail endpoint
        // fill in.
        assert!(vm_info_from_run_summary(&serde_json::json!({"host": "x"})).is_none());
        assert!(vm_info_from_run_summary(&serde_json::json!({"vm": "x"})).is_none());
    }
}
