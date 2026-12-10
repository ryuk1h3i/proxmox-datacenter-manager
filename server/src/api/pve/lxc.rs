use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Error, bail};
use serde_json::Value;

use proxmox_access_control::CachedUserInfo;
use proxmox_client::HttpApiClient;
use proxmox_router::{ApiHandler, ApiMethod, ApiResponseFuture};
use proxmox_router::{
    Permission, Router, RpcEnvironment, SubdirMap, http_bail, list_subdirs_api_method,
};
use proxmox_schema::{IntegerSchema, ObjectSchema, StringSchema, api};
use proxmox_sortable_macro::sortable;
use pve_api_types::{IsRunning, PendingConfigValue};

use pdm_api_types::remotes::REMOTE_ID_SCHEMA;
use pdm_api_types::remotes::Remote;
use pdm_api_types::guest::{CloneLxc, CreateLxc, UpdateLxc};
use pdm_api_types::{
    Authid, ConfigurationState, NODE_SCHEMA, PRIV_RESOURCE_AUDIT, PRIV_RESOURCE_CREATE, PRIV_RESOURCE_MANAGE,
    PRIV_RESOURCE_MIGRATE, PRIV_SYS_CONSOLE, RemoteUpid, SNAPSHOT_NAME_SCHEMA, VMID_SCHEMA,
};

use crate::api::nodes::vncwebsocket::required_integer_param;
use crate::api::pve::get_remote;
use crate::api::remotes::shell::TermTicketType;
use crate::connection::PveClient;

use super::{
    check_guest_delete_perms, check_guest_list_permissions, check_guest_permissions,
    connect_to_remote, connect_to_remote_by_id, new_remote_upid, push_guest_ip_address,
    raw_client_to_remote_by_id,
};

use super::find_node_for_vm;

pub const ROUTER: Router = Router::new()
    .get(&API_METHOD_LIST_LXC)
    .post(&API_METHOD_CREATE_LXC)
    .match_all("vmid", &LXC_VM_ROUTER);

const LXC_VM_ROUTER: Router = Router::new()
    .get(&list_subdirs_api_method!(LXC_VM_SUBDIRS))
    .delete(&API_METHOD_DELETE_LXC)
    .subdirs(LXC_VM_SUBDIRS);
#[sortable]
const LXC_VM_SUBDIRS: SubdirMap = &sorted!([
    (
        "config",
        &Router::new()
            .get(&API_METHOD_LXC_GET_CONFIG)
            .put(&API_METHOD_LXC_UPDATE_CONFIG)
    ),
    ("clone", &Router::new().post(&API_METHOD_LXC_CLONE)),
    ("pending", &Router::new().get(&API_METHOD_LXC_GET_PENDING)),
    (
        "ip-addresses",
        &Router::new().get(&API_METHOD_LXC_IP_ADDRESSES)
    ),
    ("firewall", &super::firewall::LXC_FW_ROUTER),
    ("rrddata", &super::rrddata::LXC_RRD_ROUTER),
    ("start", &Router::new().post(&API_METHOD_LXC_START)),
    ("status", &Router::new().get(&API_METHOD_LXC_GET_STATUS)),
    ("stop", &Router::new().post(&API_METHOD_LXC_STOP)),
    ("shutdown", &Router::new().post(&API_METHOD_LXC_SHUTDOWN)),
    ("reboot", &Router::new().post(&API_METHOD_LXC_REBOOT)),
    ("resume", &Router::new().post(&API_METHOD_LXC_RESUME)),
    ("suspend", &Router::new().post(&API_METHOD_LXC_SUSPEND)),
    ("template", &Router::new().post(&API_METHOD_LXC_TEMPLATE)),
    (
        "snapshot",
        &Router::new()
            .get(&API_METHOD_LXC_LIST_SNAPSHOTS)
            .post(&API_METHOD_LXC_CREATE_SNAPSHOT)
            .match_all("snapname", &LXC_SNAPSHOT_ROUTER)
    ),
    ("migrate", &Router::new().post(&API_METHOD_LXC_MIGRATE)),
    (
        "remote-migrate",
        &Router::new().post(&API_METHOD_LXC_REMOTE_MIGRATE)
    ),
    // the web UI uses the same route name for both guest types
    ("move_disk", &Router::new().post(&API_METHOD_LXC_MOVE_VOLUME)),
    (
        "move_volume",
        &Router::new().post(&API_METHOD_LXC_MOVE_VOLUME)
    ),
    ("resize", &Router::new().put(&API_METHOD_LXC_RESIZE_DISK)),
    (
        "termproxy",
        &Router::new().post(&API_METHOD_LXC_SHELL_TICKET)
    ),
    (
        "vncwebsocket",
        &Router::new().upgrade(&API_METHOD_LXC_WEBSOCKET)
    ),
]);

const LXC_SNAPSHOT_ROUTER: Router = Router::new()
    .delete(&API_METHOD_LXC_DELETE_SNAPSHOT)
    .subdirs(LXC_SNAPSHOT_SUBDIRS);
#[sortable]
const LXC_SNAPSHOT_SUBDIRS: SubdirMap = &sorted!([
    (
        "config",
        &Router::new().put(&API_METHOD_LXC_UPDATE_SNAPSHOT_CONFIG)
    ),
    (
        "rollback",
        &Router::new().post(&API_METHOD_LXC_ROLLBACK_SNAPSHOT)
    )
]);

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: { schema: NODE_SCHEMA },
            config: { type: CreateLxc, flatten: true },
        },
    },
    returns: { type: RemoteUpid },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}"], PRIV_RESOURCE_CREATE, false),
    },
)]
/// Create an LXC container on a remote PVE node.
pub async fn create_lxc(
    remote: String,
    node: String,
    config: CreateLxc,
) -> Result<RemoteUpid, Error> {
    let client = raw_client_to_remote_by_id(&remote)?;
    let path = format!("/api2/extjs/nodes/{node}/lxc");
    let upid = client
        .post(&path, &config)
        .await?
        .expect_json::<pve_api_types::PveUpid>()?
        .data;
    new_remote_upid(remote, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: { schema: NODE_SCHEMA, optional: true },
            vmid: { schema: VMID_SCHEMA },
            tags: {
                description: "Semicolon-separated guest tags.",
                type: String,
                optional: true,
            },
            config: { type: UpdateLxc, flatten: true },
        },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "guest", "{vmid}"], PRIV_RESOURCE_MANAGE, false),
    },
)]
/// Update common LXC container configuration properties.
pub async fn lxc_update_config(
    remote: String,
    node: Option<String>,
    vmid: u32,
    tags: Option<String>,
    config: UpdateLxc,
) -> Result<(), Error> {
    let mut config = config;
    let pve = connect_to_remote_by_id(&remote)?;
    let node = find_node_for_vm(node, vmid, pve.as_ref()).await?;
    let client = raw_client_to_remote_by_id(&remote)?;
    if let Some(tags) = tags {
        config.extra.insert("tags".into(), Value::String(tags));
    }
    let path = format!("/api2/extjs/nodes/{node}/lxc/{vmid}/config");
    client.put(&path, &config).await?.nodata()?;
    Ok(())
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: { schema: NODE_SCHEMA, optional: true },
            vmid: { schema: VMID_SCHEMA },
            disk: {
                description: "The volume to resize, e.g. 'rootfs' or 'mp0'.",
                type: String,
            },
            size: {
                description: "The new size, or a '+' prefixed increment.",
                type: String,
            },
            digest: {
                description: "Configuration digest used for optimistic locking.",
                type: String,
                optional: true,
            },
        },
    },
    returns: { type: RemoteUpid },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "guest", "{vmid}"], PRIV_RESOURCE_MANAGE, false),
    },
)]
/// Resize a volume of an LXC container.
pub async fn lxc_resize_disk(
    remote: String,
    node: Option<String>,
    vmid: u32,
    disk: String,
    size: String,
    digest: Option<String>,
) -> Result<RemoteUpid, Error> {
    let pve = connect_to_remote_by_id(&remote)?;
    let node = find_node_for_vm(node, vmid, pve.as_ref()).await?;
    let client = raw_client_to_remote_by_id(&remote)?;
    let path = format!("/api2/extjs/nodes/{node}/lxc/{vmid}/resize");
    let mut params = serde_json::json!({ "disk": disk, "size": size });
    if let Some(digest) = digest {
        params["digest"] = digest.into();
    }
    let upid = client
        .put(&path, &params)
        .await?
        .expect_json::<pve_api_types::PveUpid>()?
        .data;

    new_remote_upid(remote, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: { schema: NODE_SCHEMA, optional: true },
            vmid: { schema: VMID_SCHEMA },
            volume: {
                description: "The volume to move, e.g. 'rootfs' or 'mp0'.",
                type: String,
                optional: true,
            },
            disk: {
                description: "Alias for 'volume', as sent by the web UI.",
                type: String,
                optional: true,
            },
            storage: {
                description: "Target storage.",
                type: String,
                optional: true,
            },
            delete: {
                description: "Delete the source volume after a successful copy.",
                type: bool,
                optional: true,
            },
            digest: {
                description: "Configuration digest used for optimistic locking.",
                type: String,
                optional: true,
            },
            "target-vmid": {
                schema: VMID_SCHEMA,
                optional: true,
            },
            "target-volume": {
                description: "The config key the volume gets in the target container.",
                type: String,
                optional: true,
            },
            "target-digest": {
                description: "Configuration digest of the target container.",
                type: String,
                optional: true,
            },
            bwlimit: {
                description: "Override the I/O bandwidth limit, in KiB/s.",
                type: Integer,
                optional: true,
            },
        },
    },
    returns: { type: RemoteUpid },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "guest", "{vmid}"], PRIV_RESOURCE_MANAGE, false),
    },
)]
/// Move a volume of an LXC container to another storage or container.
#[allow(clippy::too_many_arguments)]
pub async fn lxc_move_volume(
    remote: String,
    node: Option<String>,
    vmid: u32,
    volume: Option<String>,
    disk: Option<String>,
    storage: Option<String>,
    delete: Option<bool>,
    digest: Option<String>,
    target_vmid: Option<u32>,
    target_volume: Option<String>,
    target_digest: Option<String>,
    bwlimit: Option<i64>,
) -> Result<RemoteUpid, Error> {
    let Some(volume) = volume.or(disk) else {
        bail!("missing parameter: 'volume'");
    };

    let pve = connect_to_remote_by_id(&remote)?;
    let node = find_node_for_vm(node, vmid, pve.as_ref()).await?;
    let client = raw_client_to_remote_by_id(&remote)?;
    let path = format!("/api2/extjs/nodes/{node}/lxc/{vmid}/move_volume");

    let mut params = serde_json::json!({ "volume": volume });
    let optional: [(&str, Value); 7] = [
        ("storage", storage.into()),
        ("delete", delete.into()),
        ("digest", digest.into()),
        ("target-vmid", target_vmid.into()),
        ("target-volume", target_volume.into()),
        ("target-digest", target_digest.into()),
        ("bwlimit", bwlimit.into()),
    ];
    for (key, value) in optional {
        if !value.is_null() {
            params[key] = value;
        }
    }

    let upid = client
        .post(&path, &params)
        .await?
        .expect_json::<pve_api_types::PveUpid>()?
        .data;

    new_remote_upid(remote, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: { schema: NODE_SCHEMA, optional: true },
            vmid: { schema: VMID_SCHEMA },
            config: { type: CloneLxc, flatten: true },
        },
    },
    returns: { type: RemoteUpid },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}"], PRIV_RESOURCE_CREATE, false),
    },
)]
/// Clone an LXC container or template.
pub async fn lxc_clone(
    remote: String,
    node: Option<String>,
    vmid: u32,
    config: CloneLxc,
) -> Result<RemoteUpid, Error> {
    let pve = connect_to_remote_by_id(&remote)?;
    let node = find_node_for_vm(node, vmid, pve.as_ref()).await?;
    let client = raw_client_to_remote_by_id(&remote)?;
    let path = format!("/api2/extjs/nodes/{node}/lxc/{vmid}/clone");
    let upid = client
        .post(&path, &config)
        .await?
        .expect_json::<pve_api_types::PveUpid>()?
        .data;
    new_remote_upid(remote, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
        },
    },
    returns: {
        type: Array,
        description: "Get a list of containers.",
        items: { type: pve_api_types::LxcEntry },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// Query the remote's list of lxc containers. If no node is provided, the all nodes are queried.
pub async fn list_lxc(
    remote: String,
    node: Option<String>,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<Vec<pve_api_types::LxcEntry>, Error> {
    // FIXME: top_level_allowed is always true because of schema check above, replace with Anybody
    // and fine-grained checks once those are implemented for all API calls..
    let (auth_id, user_info, top_level_allowed) = check_guest_list_permissions(&remote, rpcenv)?;

    let pve = connect_to_remote_by_id(&remote)?;

    let list = if let Some(node) = node {
        pve.list_lxc(&node).await?
    } else {
        let mut list = Vec::new();
        for node in pve.list_nodes().await? {
            list.extend(pve.list_lxc(&node.node).await?);
        }
        list
    };

    if top_level_allowed {
        return Ok(list);
    }

    Ok(list
        .into_iter()
        .filter(|entry| {
            check_guest_permissions(
                &auth_id,
                &user_info,
                &remote,
                PRIV_RESOURCE_AUDIT,
                entry.vmid,
            )
        })
        .collect())
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
            state: { type: ConfigurationState },
            snapshot: {
                schema: SNAPSHOT_NAME_SCHEMA,
                optional: true,
            },
        },
    },
    returns: { type: pve_api_types::LxcConfig },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "guest", "{vmid}"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// Get the configuration of an lxc container from a remote. If a node is provided, the container
/// must be on that node, otherwise the node is determined automatically.
pub async fn lxc_get_config(
    remote: String,
    node: Option<String>,
    vmid: u32,
    state: ConfigurationState,
    snapshot: Option<String>,
) -> Result<pve_api_types::LxcConfig, Error> {
    let pve = connect_to_remote_by_id(&remote)?;

    let node = find_node_for_vm(node, vmid, pve.as_ref()).await?;

    Ok(pve
        .lxc_get_config(&node, vmid, state.current(), snapshot)
        .await?)
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
        },
    },
    returns: {
        description: "IP addresses currently configured in the container.",
        type: Array,
        items: {
            description: "An IP address.",
            type: String,
        },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "guest", "{vmid}"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// Get the IP addresses of a running container. Only works while the container is running.
pub async fn lxc_ip_addresses(
    remote: String,
    node: Option<String>,
    vmid: u32,
) -> Result<Vec<String>, Error> {
    let pve = connect_to_remote_by_id(&remote)?;
    let node = find_node_for_vm(node, vmid, pve.as_ref()).await?;

    let client = raw_client_to_remote_by_id(&remote)?;
    let path = format!("/api2/extjs/nodes/{node}/lxc/{vmid}/interfaces");
    let interfaces = client.get(&path).await?.expect_json::<Value>()?.data;

    let mut addresses = Vec::new();
    for interface in interfaces
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        if interface.get("name").and_then(Value::as_str) == Some("lo") {
            continue;
        }
        for key in ["inet", "inet6"] {
            if let Some(address) = interface.get(key).and_then(Value::as_str) {
                push_guest_ip_address(&mut addresses, address);
            }
        }
    }

    Ok(addresses)
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
        },
    },
    // Note: the trait `ApiType` is not implemented for `PendingConfigValue` because it contains Value
    // returns: { description: "Configuration property with pending changes.", type: Array, items: { type: PendingConfigValue, }},
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "guest", "{vmid}"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// Get the pending configuration of a lxc container from a remote. If a node is provided, the container must be on that
/// node, otherwise the node is determined automatically.
pub async fn lxc_get_pending(
    remote: String,
    node: Option<String>,
    vmid: u32,
) -> Result<Vec<PendingConfigValue>, Error> {
    let pve = connect_to_remote_by_id(&remote)?;

    let node = find_node_for_vm(node, vmid, pve.as_ref()).await?;

    Ok(pve.lxc_get_pending(&node, vmid).await?)
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
        },
    },
    returns: { type: pve_api_types::LxcStatus },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "guest", "{vmid}"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// Get the status of an LXC guest from a remote. If a node is provided, the guest must be on that
/// node, otherwise the node is determined automatically.
pub async fn lxc_get_status(
    remote: String,
    node: Option<String>,
    vmid: u32,
) -> Result<pve_api_types::LxcStatus, Error> {
    let pve = connect_to_remote_by_id(&remote)?;

    let node = find_node_for_vm(node, vmid, pve.as_ref()).await?;

    Ok(pve.lxc_get_status(&node, vmid).await?)
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
        },
    },
    returns: { type: RemoteUpid },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "guest", "{vmid}"], PRIV_RESOURCE_MANAGE, false),
    },
)]
/// Start a remote lxc container.
pub async fn lxc_start(
    remote: String,
    node: Option<String>,
    vmid: u32,
) -> Result<RemoteUpid, Error> {
    let pve = connect_to_remote_by_id(&remote)?;

    let node = find_node_for_vm(node, vmid, pve.as_ref()).await?;

    let upid = pve.start_lxc_async(&node, vmid, Default::default()).await?;

    new_remote_upid(remote, upid).await
}

async fn lxc_raw_action(
    remote: String,
    node: Option<String>,
    vmid: u32,
    action: &str,
) -> Result<RemoteUpid, Error> {
    let pve = connect_to_remote_by_id(&remote)?;
    let node = find_node_for_vm(node, vmid, pve.as_ref()).await?;
    let client = raw_client_to_remote_by_id(&remote)?;
    let path = format!("/api2/extjs/nodes/{node}/lxc/{vmid}/status/{action}");
    let upid = client
        .post(&path, &serde_json::json!({}))
        .await?
        .expect_json::<pve_api_types::PveUpid>()?
        .data;
    new_remote_upid(remote, upid).await
}

macro_rules! lxc_action {
    ($name:ident, $action:literal, $doc:literal) => {
        #[api(
            input: {
                properties: {
                    remote: { schema: REMOTE_ID_SCHEMA },
                    node: { schema: NODE_SCHEMA, optional: true },
                    vmid: { schema: VMID_SCHEMA },
                },
            },
            returns: { type: RemoteUpid },
            access: {
                permission: &Permission::Privilege(&["resource", "{remote}", "guest", "{vmid}"], PRIV_RESOURCE_MANAGE, false),
            },
        )]
        #[doc = $doc]
        pub async fn $name(
            remote: String,
            node: Option<String>,
            vmid: u32,
        ) -> Result<RemoteUpid, Error> {
            lxc_raw_action(remote, node, vmid, $action).await
        }
    };
}

lxc_action!(lxc_reboot, "reboot", "Reboot an LXC container.");
lxc_action!(lxc_resume, "resume", "Resume an LXC container.");
lxc_action!(lxc_suspend, "suspend", "Suspend an LXC container.");

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: { schema: NODE_SCHEMA, optional: true },
            vmid: { schema: VMID_SCHEMA },
        },
    },
    returns: { type: RemoteUpid },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "guest", "{vmid}"], PRIV_RESOURCE_MANAGE, false),
    },
)]
/// Convert a stopped LXC container into a template.
pub async fn lxc_template(
    remote: String,
    node: Option<String>,
    vmid: u32,
) -> Result<RemoteUpid, Error> {
    let pve = connect_to_remote_by_id(&remote)?;
    let node = find_node_for_vm(node, vmid, pve.as_ref()).await?;
    let client = raw_client_to_remote_by_id(&remote)?;
    let path = format!("/api2/extjs/nodes/{node}/lxc/{vmid}/template");
    let upid = client
        .post(&path, &serde_json::json!({}))
        .await?
        .expect_json::<pve_api_types::PveUpid>()?
        .data;
    new_remote_upid(remote, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
        },
    },
    returns: { type: RemoteUpid },
    access: { permission: &Permission::Anybody },
)]
/// Permanently destroy an LXC container.
pub async fn delete_lxc(
    remote: String,
    node: Option<String>,
    vmid: u32,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<RemoteUpid, Error> {
    check_guest_delete_perms(rpcenv, &remote, vmid)?;
    let pve = connect_to_remote_by_id(&remote)?;
    let node = find_node_for_vm(node, vmid, pve.as_ref()).await?;
    let client = raw_client_to_remote_by_id(&remote)?;
    let path = format!("/api2/extjs/nodes/{node}/lxc/{vmid}");
    let upid = client
        .delete(&path)
        .await?
        .expect_json::<pve_api_types::PveUpid>()?
        .data;
    new_remote_upid(remote, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
        },
    },
    returns: {
        type: Array,
        description: "The list of snapshots, including the current state as 'current'.",
        items: { type: pve_api_types::LxcSnapshot },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "guest", "{vmid}"], PRIV_RESOURCE_AUDIT, false),
    },
)]
/// List the snapshots of a remote lxc container.
pub async fn lxc_list_snapshots(
    remote: String,
    node: Option<String>,
    vmid: u32,
) -> Result<Vec<pve_api_types::LxcSnapshot>, Error> {
    let pve = connect_to_remote_by_id(&remote)?;
    let node = find_node_for_vm(node, vmid, pve.as_ref()).await?;
    Ok(pve.lxc_list_snapshots(&node, vmid).await?)
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
            snapname: { schema: SNAPSHOT_NAME_SCHEMA },
            description: {
                type: String,
                description: "A textual description or comment.",
                optional: true,
            },
        },
    },
    returns: { type: RemoteUpid },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "guest", "{vmid}"], PRIV_RESOURCE_MANAGE, false),
    },
)]
/// Create a snapshot of a remote lxc container.
pub async fn lxc_create_snapshot(
    remote: String,
    node: Option<String>,
    vmid: u32,
    snapname: String,
    description: Option<String>,
) -> Result<RemoteUpid, Error> {
    let pve = connect_to_remote_by_id(&remote)?;
    let node = find_node_for_vm(node, vmid, pve.as_ref()).await?;
    let params = pve_api_types::CreateLxcSnapshot {
        snapname,
        description,
    };
    let upid = pve.snapshot_lxc(&node, vmid, params).await?;
    new_remote_upid(remote, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
            snapname: { schema: SNAPSHOT_NAME_SCHEMA },
        },
    },
    returns: { type: RemoteUpid },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "guest", "{vmid}"], PRIV_RESOURCE_MANAGE, false),
    },
)]
/// Delete a snapshot of a remote lxc container.
pub async fn lxc_delete_snapshot(
    remote: String,
    node: Option<String>,
    vmid: u32,
    snapname: String,
) -> Result<RemoteUpid, Error> {
    let pve = connect_to_remote_by_id(&remote)?;
    let node = find_node_for_vm(node, vmid, pve.as_ref()).await?;
    let upid = pve
        .delete_lxc_snapshot(&node, vmid, &snapname, Default::default())
        .await?;
    new_remote_upid(remote, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
            snapname: { schema: SNAPSHOT_NAME_SCHEMA },
            start: {
                type: bool,
                optional: true,
                description: "Start the container after a successful rollback.",
            },
        },
    },
    returns: { type: RemoteUpid },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "guest", "{vmid}"], PRIV_RESOURCE_MANAGE, false),
    },
)]
/// Roll back a remote lxc container to a snapshot. This is destructive: it reverts the container's
/// disk and configuration to that snapshot. Optionally starts the container afterwards.
pub async fn lxc_rollback_snapshot(
    remote: String,
    node: Option<String>,
    vmid: u32,
    snapname: String,
    start: Option<bool>,
) -> Result<RemoteUpid, Error> {
    let pve = connect_to_remote_by_id(&remote)?;
    let node = find_node_for_vm(node, vmid, pve.as_ref()).await?;
    let params = pve_api_types::RollbackLxcSnapshot { start };
    let upid = pve
        .rollback_lxc_snapshot(&node, vmid, &snapname, params)
        .await?;
    new_remote_upid(remote, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
            snapname: { schema: SNAPSHOT_NAME_SCHEMA },
            description: {
                type: String,
                description: "A textual description or comment.",
                optional: true,
            },
        },
    },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "guest", "{vmid}"], PRIV_RESOURCE_MANAGE, false),
    },
)]
/// Update a remote lxc container snapshot's description. This is synchronous (no worker task).
pub async fn lxc_update_snapshot_config(
    remote: String,
    node: Option<String>,
    vmid: u32,
    snapname: String,
    description: Option<String>,
) -> Result<(), Error> {
    let pve = connect_to_remote_by_id(&remote)?;
    let node = find_node_for_vm(node, vmid, pve.as_ref()).await?;
    let params = pve_api_types::UpdateLxcSnapshotConfig { description };
    pve.update_lxc_snapshot_config(&node, vmid, &snapname, params)
        .await?;
    Ok(())
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
        },
    },
    returns: { type: RemoteUpid },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "guest", "{vmid}"], PRIV_RESOURCE_MANAGE, false),
    },
)]
/// Stop a remote lxc container.
pub async fn lxc_stop(
    remote: String,
    node: Option<String>,
    vmid: u32,
) -> Result<RemoteUpid, Error> {
    let pve = connect_to_remote_by_id(&remote)?;

    let node = find_node_for_vm(node, vmid, pve.as_ref()).await?;

    let upid = pve.stop_lxc_async(&node, vmid, Default::default()).await?;

    new_remote_upid(remote, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
        },
    },
    returns: { type: RemoteUpid },
    access: {
        permission: &Permission::Privilege(&["resource", "{remote}", "guest", "{vmid}"], PRIV_RESOURCE_MANAGE, false),
    },
)]
/// Perform a shutdown of a remote lxc container.
pub async fn lxc_shutdown(
    remote: String,
    node: Option<String>,
    vmid: u32,
) -> Result<RemoteUpid, Error> {
    let pve = connect_to_remote_by_id(&remote)?;

    let node = find_node_for_vm(node, vmid, pve.as_ref()).await?;

    let upid = pve
        .shutdown_lxc_async(&node, vmid, Default::default())
        .await?;

    new_remote_upid(remote, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            target: { schema: NODE_SCHEMA },
            vmid: { schema: VMID_SCHEMA },
            online: {
                type: bool,
                description: "Attempt an online migration if the container is running.",
                optional: true,
            },
            restart: {
                type: bool,
                description: "Perform a restart-migration if the container is running.",
                optional: true,
            },
            "target-storage": {
                description: "List of storage mappings",
                optional: true,
                items: {
                    description: "Mappings of source storages to target storages.",
                    type: String,
                },
                type: Array,
            },
            bwlimit: {
                description: "Override I/O bandwidth limit (in KiB/s).",
                optional: true,
            },
            timeout: {
                description: "Shutdown timeout for restart-migrations.",
                optional: true,
            },
        },
    },
    returns: { type: RemoteUpid },
    access: {
        permission: &Permission::And(&[
            &Permission::Privilege(&["resource", "{remote}", "guest", "{vmid}"], PRIV_RESOURCE_MIGRATE, false),
        ]),
    },
)]
/// Perform an in-cluster migration of a VM.
#[allow(clippy::too_many_arguments)]
pub async fn lxc_migrate(
    remote: String,
    node: Option<String>,
    vmid: u32,
    bwlimit: Option<u64>,
    restart: Option<bool>,
    online: Option<bool>,
    target: String,
    target_storage: Option<Vec<String>>,
    timeout: Option<i64>,
) -> Result<RemoteUpid, Error> {
    let bwlimit = bwlimit.map(|n| n as f64);

    log::info!("in-cluster migration requested for remote {remote:?} ct {vmid} to node {target:?}");

    let pve = connect_to_remote_by_id(&remote)?;

    let node = find_node_for_vm(node, vmid, pve.as_ref()).await?;

    if node == target {
        bail!("refusing migration to the same node");
    }

    let params = pve_api_types::MigrateLxc {
        skip_config_check: None,
        bwlimit,
        online,
        restart,
        target,
        target_storage,
        timeout,
    };
    let upid = pve.migrate_lxc(&node, vmid, params).await?;

    new_remote_upid(remote, upid).await
}

#[api(
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            target: { schema: REMOTE_ID_SCHEMA },
            node: {
                schema: NODE_SCHEMA,
                optional: true,
            },
            vmid: { schema: VMID_SCHEMA },
            "target-vmid": {
                optional: true,
                schema: VMID_SCHEMA,
            },
            delete: {
                description: "Delete the original VM and related data after successful migration.",
                optional: true,
                default: false,
            },
            online: {
                type: bool,
                description: "Perform an online migration if the vm is running.",
                optional: true,
                default: false,
            },
            "target-storage": {
                description: "List of storage mappings",
                items: {
                    description: "Mappings of source storages to target storages.",
                    type: String,
                },
                type: Array,
            },
            "target-bridge": {
                description: "List of bridge mappings",
                items: {
                    description: "Mappings of source bridges to remote bridges.",
                    type: String,
                },
                type: Array,
            },
            bwlimit: {
                description: "Override I/O bandwidth limit (in KiB/s).",
                optional: true,
            },
            restart: {
                description: "Perform a restart-migration.",
                optional: true,
            },
            timeout: {
                description: "Add a shutdown timeout for the restart-migration.",
                optional: true,
            },
            // TODO better to change remote migration to proxy to node?
            "target-endpoint": {
                type: String,
                optional: true,
                description: "The target endpoint to use for the connection.",
            },
        },
    },
    returns: { type: RemoteUpid },
    access: {
        permission:
            &Permission::Privilege(&["resource", "{remote}", "guest", "{vmid}"], PRIV_RESOURCE_MIGRATE, false),
        description: "requires PRIV_RESOURCE_MIGRATE on /resource/{remote}/guest/{vmid} for source and target remove and vmid",
    },
)]
/// Perform a remote migration of an lxc container.
#[allow(clippy::too_many_arguments)]
pub async fn lxc_remote_migrate(
    remote: String, // this is the source
    target: String, // this is the destination remote name
    node: Option<String>,
    vmid: u32,
    target_vmid: Option<u32>,
    delete: bool,
    online: bool,
    target_storage: Vec<String>,
    target_bridge: Vec<String>,
    bwlimit: Option<u64>,
    restart: Option<bool>,
    timeout: Option<i64>,
    target_endpoint: Option<String>,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<RemoteUpid, Error> {
    let user_info = CachedUserInfo::new()?;
    let auth_id: Authid = rpcenv
        .get_auth_id()
        .context("no authid available")?
        .parse()?;
    let target_privs = user_info.lookup_privs(
        &auth_id,
        &[
            "resource",
            &target,
            "guest",
            &target_vmid.unwrap_or(vmid).to_string(),
        ],
    );
    if target_privs & PRIV_RESOURCE_MIGRATE == 0 {
        http_bail!(
            FORBIDDEN,
            "missing PRIV_RESOURCE_MIGRATE on target remote+vmid"
        );
    }
    if delete {
        check_guest_delete_perms(rpcenv, &remote, vmid)?;
    }

    let source = remote; // let's stick to "source" and "target" naming

    log::info!("remote migration requested");

    if source == target {
        bail!("source and destination clusters must be different");
    }

    let (remotes, _) = pdm_config::remotes::config()?;
    let target = get_remote(&remotes, &target)?;
    let source_conn = connect_to_remote(&remotes, &source)?;

    let node = find_node_for_vm(node, vmid, source_conn.as_ref()).await?;

    let target_node = super::select_migration_target_node(target, target_endpoint.as_deref())?;
    let target_endpoint = super::build_migration_endpoint(target, target_node)?;

    // PVE starts the CT on the target before deleting the source: if that start fails, the source
    // stays locked ('migrate') and an API token cannot unlock it. So restart around PVE instead.
    let restart_here = delete
        && restart.unwrap_or(false)
        && source_conn.lxc_get_status(&node, vmid).await?.status == IsRunning::Running;
    if restart_here {
        log::info!("shutting down CT {vmid} on node {node:?} before the remote migration");
        shutdown_lxc_and_wait(source_conn.as_ref(), &node, vmid, timeout).await?;
    }

    log::info!("forwarding remote migration requested");
    let params = pve_api_types::RemoteMigrateLxc {
        allow_new_uid: None,
        target_bridge,
        target_storage,
        delete: Some(delete),
        online: Some(online),
        target_vmid,
        target_endpoint,
        bwlimit: bwlimit.map(|limit| limit as f64),
        restart: if restart_here { None } else { restart },
        timeout: if restart_here { None } else { timeout },
    };
    log::info!("migrating vm {vmid} of node {node:?}");
    let upid = match source_conn.remote_migrate_lxc(&node, vmid, params).await {
        Ok(upid) => upid,
        Err(err) => {
            if restart_here {
                start_lxc_logged(source_conn.as_ref(), &node, vmid).await;
            }
            return Err(err.into());
        }
    };

    if restart_here {
        let target_conn = super::connect(target)?;
        let target_remote = target.id.clone();
        let target_vmid = target_vmid.unwrap_or(vmid);
        let source_conn = Arc::clone(&source_conn);
        let upid = upid.to_string();
        tokio::spawn(async move {
            start_after_remote_migration(
                source_conn,
                node,
                vmid,
                upid,
                target_conn,
                target_remote,
                target_vmid,
            )
            .await
        });
    }

    new_remote_upid(source, upid).await
}

const TASK_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Poll a PVE task until it finishes and return whether it succeeded.
async fn wait_for_pve_task(pve: &PveClient, node: &str, upid: &str) -> Result<bool, Error> {
    let mut failed_polls = 0;
    loop {
        tokio::time::sleep(TASK_POLL_INTERVAL).await;
        match pve.get_task_status(node, upid).await {
            Ok(status) if !status.is_running() => {
                return Ok(status.finished_successfully() == Some(true));
            }
            Ok(_) => failed_polls = 0,
            // migrations can run for hours, don't give up on a short connection hiccup
            Err(err) if failed_polls < 12 => {
                failed_polls += 1;
                log::warn!("could not query status of task {upid} - {err}");
            }
            Err(err) => return Err(err.into()),
        }
    }
}

/// Shut down a container like PVE's restart migration does: graceful first, forced after timeout.
async fn shutdown_lxc_and_wait(
    pve: &PveClient,
    node: &str,
    vmid: u32,
    timeout: Option<i64>,
) -> Result<(), Error> {
    let params = pve_api_types::ShutdownLxc {
        force_stop: Some(true),
        timeout: Some(timeout.unwrap_or(180).max(0) as u64),
    };
    let upid = pve.shutdown_lxc_async(node, vmid, params).await?;
    if !wait_for_pve_task(pve, node, &upid.to_string()).await? {
        bail!("could not shut down CT {vmid} for the migration");
    }
    Ok(())
}

async fn start_lxc_logged(pve: &PveClient, node: &str, vmid: u32) {
    if let Err(err) = pve.start_lxc_async(node, vmid, Default::default()).await {
        log::error!("could not start CT {vmid} on node {node:?} - {err}");
    }
}

/// Finish a restart migration handled by PDM: start the migrated CT on the target, or the
/// source CT again if the migration failed.
async fn start_after_remote_migration(
    source: Arc<PveClient>,
    source_node: String,
    vmid: u32,
    upid: String,
    target: Arc<PveClient>,
    target_remote: String,
    target_vmid: u32,
) {
    match wait_for_pve_task(source.as_ref(), &source_node, &upid).await {
        Ok(true) => {
            let started = async {
                let node = find_node_for_vm(None, target_vmid, target.as_ref()).await?;
                let upid = target
                    .start_lxc_async(&node, target_vmid, Default::default())
                    .await?;
                new_remote_upid(target_remote.clone(), upid).await
            };
            if let Err(err) = started.await {
                log::error!(
                    "remote migration of CT {vmid}: could not start CT {target_vmid} on remote \
                    {target_remote:?} - {err}"
                );
            }
        }
        // the source is only unlocked when its config was not migrated, otherwise this fails
        Ok(false) => start_lxc_logged(source.as_ref(), &source_node, vmid).await,
        Err(err) => log::error!("remote migration of CT {vmid}: lost track of task {upid} - {err}"),
    }
}

fn encode_term_ticket_path(remote: &str, vmid: u32) -> String {
    format!("/lxc-shell/{remote}/{vmid}")
}

#[api(
    protected: true,
    input: {
        properties: {
            remote: { schema: REMOTE_ID_SCHEMA },
            vmid: { schema: VMID_SCHEMA },
        },
    },
    returns: {
        type: Object,
        description: "Object with the user and ticket",
        properties: {
            user: {
                description: "User that obtained the VNC ticket.",
                type: String,
            },
            port: {
                description: "Always '0'.",
                type: Integer,
            }
        }
    },
    access: {
        description: "Restricted to users",
        permission: &Permission::Privilege(&["resource", "{remote}", "guest", "{vmid}"], PRIV_SYS_CONSOLE, false),
    }
)]
/// Call termproxy and return shell ticket
fn lxc_shell_ticket(
    remote: String,
    vmid: u32,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<Value, Error> {
    crate::api::remotes::shell::create_term_ticket(
        rpcenv,
        move || encode_term_ticket_path(&remote, vmid),
        move || TermTicketType::Lxc,
    )
}

#[sortable]
pub const API_METHOD_LXC_WEBSOCKET: ApiMethod = ApiMethod::new(
    &ApiHandler::AsyncHttp(&upgrade_to_websocket),
    &ObjectSchema::new(
        "Upgraded to websocket",
        &sorted!([
            ("remote", false, &REMOTE_ID_SCHEMA),
            ("vmid", false, &VMID_SCHEMA),
            (
                "vncticket",
                false,
                &StringSchema::new("Terminal ticket").schema()
            ),
            ("port", false, &IntegerSchema::new("Terminal port").schema()),
        ]),
    ),
)
.access(
    Some("The user needs Sys.Console on /resource/{remote}/guest/{vmid}."),
    &Permission::Privilege(
        &["resource", "{remote}", "guest", "{vmid}"],
        PRIV_SYS_CONSOLE,
        false,
    ),
);

fn upgrade_to_websocket(
    parts: http::request::Parts,
    req_body: hyper::body::Incoming,
    param: Value,
    _info: &ApiMethod,
    rpcenv: Box<dyn RpcEnvironment>,
) -> ApiResponseFuture {
    Box::pin(upgrade_to_websocket_do(parts, req_body, param, rpcenv))
}

crate::api::remotes::shell::upgrade_to_websocket_impl! {
    upgrade_to_websocket_do,
    |param: &Value| -> Result<u32, Error> {
        Ok(u32::try_from(required_integer_param(param, "vmid")?)?)
    },
    |remote, &vmid| encode_term_ticket_path(remote, vmid),
    TermTicketType,
    async |
        remote: &Remote,
        vmid: &u32,
        kind: TermTicketType,
    | -> Result<(String, i64, String, bool), Error> {
        if remote.ty != pdm_api_types::remotes::RemoteType::Pve {
            bail!("expected a PVE remote type for console ticket");
        }
        if kind != TermTicketType::Lxc {
            bail!("expected ticket for an LXC terminal, got: '{kind}'");
        }
        let vmid = *vmid;
        let pve = crate::connection::make_pve_client(remote)?;
        let node = find_node_for_vm(None, vmid, pve.as_ref()).await?;
        let ticket = pve.lxc_termproxy(&node, vmid).await?;
        Ok((ticket.ticket, ticket.port, node, true))
    },
    |vmid: u32, node: String, ticket: &str, port: i64| {
         proxmox_client::ApiPathBuilder::new(format!(
            "/api2/json/nodes/{node}/lxc/{vmid}/vncwebsocket"
        ))
        .arg("vncticket", ticket)
        .arg("port", port)
        .build()
    },
}
