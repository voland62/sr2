//! Native chassis. Keep gameplay and camera entities alive while Bevy reads the GLB.
use bevy::{
    asset::{AssetPlugin, LoadState, RecursiveDependencyLoadState},
    gltf::{GltfMaterial, GltfMesh, GltfNode},
    pbr::gltf::standard_material_from_gltf_material,
    prelude::*,
};
use sr2_protocol::{PLAYER_COLOR_PALETTE, player_color_rgb};

const MODEL: &str = "models/chassis/lynx_low.glb";

pub fn asset_plugin() -> AssetPlugin {
    // cargo run may set CARGO_MANIFEST_DIR to crates/app-desktop.
    let path = std::env::var_os("BEVY_ASSET_ROOT")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .filter(|p| p.join("assets").is_dir())
        })
        .unwrap_or_else(|| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."));
    AssetPlugin {
        file_path: path.join("assets").to_string_lossy().into_owned(),
        ..default()
    }
}

pub struct ChassisPlugin;
impl Plugin for ChassisPlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(
            Startup,
            |mut commands: Commands, server: Res<AssetServer>| {
                commands.insert_resource(Chassis::Loading(server.load(MODEL)));
            },
        )
        .add_systems(PostUpdate, install.before(TransformSystems::Propagate));
    }
}

#[derive(Component)]
pub struct PendingChassis(pub usize);

#[derive(Resource)]
enum Chassis {
    Loading(Handle<Gltf>),
    Ready(Vec<Part>),
    Failed,
}

struct Part {
    mesh: Handle<Mesh>,
    transform: Transform,
    materials: Vec<Handle<StandardMaterial>>,
}

fn install(
    mut commands: Commands,
    mut chassis: ResMut<Chassis>,
    server: Res<AssetServer>,
    gltfs: Res<Assets<Gltf>>,
    nodes: Res<Assets<GltfNode>>,
    meshes: Res<Assets<GltfMesh>>,
    sources: Res<Assets<GltfMaterial>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    pending: Query<(Entity, &PendingChassis)>,
) {
    if let Chassis::Loading(handle) = &*chassis {
        match server.get_load_states(handle.id()) {
            Some((LoadState::Failed(e), _, _))
            | Some((_, _, RecursiveDependencyLoadState::Failed(e))) => {
                warn!("Lynx: {e}, using box");
                *chassis = Chassis::Failed;
                return;
            }
            Some((LoadState::Loaded, _, RecursiveDependencyLoadState::Loaded)) => {}
            _ => return,
        }
        let Some(gltf) = gltfs.get(handle) else {
            return;
        };
        // The chassis contract uses flat nodes. Reuse GPU meshes and material handles
        // across every occurrence and player. Only Team gets a palette of materials.
        let mut palette = std::collections::HashMap::new();
        let mut parts = Vec::new();
        let team = gltf.named_materials.get("Team");
        for h in &gltf.nodes {
            let Some(node) = nodes.get(h) else { return };
            if !node.children.is_empty() || node.skin.is_some() {
                warn!("Lynx: expected flat static nodes, using box");
                *chassis = Chassis::Failed;
                return;
            }
            let Some(mesh) = node.mesh.as_ref().and_then(|h| meshes.get(h)) else {
                continue;
            };
            for prim in &mesh.primitives {
                let Some(source) = prim.material.as_ref().and_then(|m| sources.get(m)) else {
                    warn!("Lynx: missing material, using box");
                    *chassis = Chassis::Failed;
                    return;
                };
                let variants = palette.entry(prim.material.clone()).or_insert_with(|| {
                    let base = standard_material_from_gltf_material(source);
                    if prim.material.as_ref() == team {
                        (0..PLAYER_COLOR_PALETTE.len())
                            .map(|i| {
                                let [r, g, b] = player_color_rgb(i as u8);
                                materials.add(StandardMaterial {
                                    base_color: Color::srgb(r, g, b),
                                    ..base.clone()
                                })
                            })
                            .collect::<Vec<_>>()
                    } else {
                        vec![materials.add(base)]
                    }
                });
                parts.push(Part {
                    mesh: prim.mesh.clone(),
                    transform: node.transform,
                    materials: variants.clone(),
                });
            }
        }
        if parts.is_empty() || team.is_none() {
            warn!("Lynx: no geometry or Team material, using box");
            *chassis = Chassis::Failed;
            return;
        }
        info!(
            "Lynx ready: {} meshes, {} parts",
            gltf.meshes.len(),
            parts.len()
        );
        *chassis = Chassis::Ready(parts);
    }
    let Chassis::Ready(parts) = &*chassis else {
        return;
    };
    for (entity, PendingChassis(color)) in &pending {
        commands
            .entity(entity)
            .remove::<(PendingChassis, Mesh3d, MeshMaterial3d<StandardMaterial>)>()
            .insert(Visibility::Inherited)
            .with_children(|root| {
                for part in parts {
                    let mat = part.materials.get(*color).unwrap_or(&part.materials[0]);
                    root.spawn((
                        Mesh3d(part.mesh.clone()),
                        MeshMaterial3d(mat.clone()),
                        part.transform,
                    ));
                }
            });
    }
}
