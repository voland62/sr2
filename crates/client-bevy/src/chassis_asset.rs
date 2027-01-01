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
        .add_systems(PostUpdate, install.before(TransformSystems::Propagate))
        .add_systems(PostUpdate, scroll_treads.after(TransformSystems::Propagate));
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
    is_tread: bool,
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
        // across players, except for the independently animated Tread materials.
        let mut palette = std::collections::HashMap::new();
        let mut parts = Vec::new();
        let team = gltf.named_materials.get("Team");
        let tread = gltf.named_materials.get("Tread");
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
                    is_tread: prim.material.as_ref() == tread,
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
                    let mut child = root.spawn((Mesh3d(part.mesh.clone()), part.transform));
                    if part.is_tread {
                        // Only the UV uniform is independent. Image and mesh handles stay shared.
                        let instance = materials.get(mat).expect("retained tread template").clone();
                        child.insert((MeshMaterial3d(materials.add(instance)), Tread::default()));
                    } else {
                        child.insert(MeshMaterial3d(mat.clone()));
                    }
                }
            });
    }
}

// The straight 0.74 m ground run spans 7.57286 UV repeats in lynx_low.glb.
const LINK_PITCH: f32 = 0.74 / 7.57286;

#[derive(Component, Default)]
struct Tread {
    previous: Option<(Vec3, Vec3)>,
}

impl Tread {
    fn travel(&mut self, pose: &GlobalTransform) -> f32 {
        let center = pose.translation();
        let forward = *pose.forward();
        let Some((prev, heading)) = self.previous.replace((center, forward)) else {
            return 0.0;
        };
        // Each center already follows its own arc around the chassis pivot.
        // Project onto the mid-frame heading to ignore lateral slip on a turn.
        (center - prev).dot((heading + forward).normalize_or_zero())
    }
}

fn scroll_treads(
    mut treads: Query<
        (
            &GlobalTransform,
            &MeshMaterial3d<StandardMaterial>,
            &mut Tread,
        ),
        Changed<GlobalTransform>,
    >,
    mut materials: ResMut<Assets<StandardMaterial>>,
) {
    for (pose, handle, mut tread) in &mut treads {
        let distance = tread.travel(pose);
        if distance == 0.0 {
            continue;
        }
        if let Some(mut material) = materials.get_mut(&handle.0) {
            // V grows along local -Z on the underside. The left node is rotated
            // by pi, so using its own forward axis also accounts for reversed UVs.
            let v = &mut material.uv_transform.translation.y;
            *v = (*v + distance / LINK_PITCH).rem_euclid(1.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn belt_pose(x: f32, center: Vec3, yaw: f32) -> GlobalTransform {
        let rotation = Quat::from_rotation_y(yaw);
        let mount = if x < 0.0 {
            Quat::from_rotation_y(std::f32::consts::PI)
        } else {
            Quat::IDENTITY
        };
        GlobalTransform::from(
            Transform::from_translation(center + rotation * Vec3::X * x)
                .with_rotation(rotation * mount),
        )
    }

    #[test]
    fn opposite_uv_axes_reverse_and_stop_without_slip() {
        let mut app = App::new();
        app.init_resource::<Assets<StandardMaterial>>()
            .add_systems(Update, scroll_treads);
        let mut belts = Vec::new();
        for x in [-0.45, 0.45] {
            let handle = app
                .world_mut()
                .resource_mut::<Assets<StandardMaterial>>()
                .add(StandardMaterial::default());
            let id = app
                .world_mut()
                .spawn((
                    belt_pose(x, Vec3::ZERO, 0.0),
                    MeshMaterial3d(handle.clone()),
                    Tread::default(),
                ))
                .id();
            belts.push((id, handle, x));
        }
        app.update();
        for (links, lateral, expected) in [
            (1.25, 0.0, [0.75, 0.25]),
            (-0.25, 0.0, [0.25, 0.75]),
            (-0.25, 0.0, [0.25, 0.75]),
            (-0.25, 0.2, [0.25, 0.75]),
        ] {
            for &(id, _, x) in &belts {
                let pos = Vec3::new(lateral, 0.0, -links * LINK_PITCH);
                app.world_mut()
                    .entity_mut(id)
                    .insert(belt_pose(x, pos, 0.0));
            }
            app.update();
            for ((_, handle, _), target) in belts.iter().zip(expected) {
                let mat = app
                    .world()
                    .resource::<Assets<StandardMaterial>>()
                    .get(handle)
                    .unwrap();
                assert!((mat.uv_transform.translation.y - target).abs() < 1e-5);
            }
        }
    }

    #[test]
    fn pivot_in_place_produces_opposite_ground_motion() {
        for x in [-0.45, 0.45] {
            let mut tread = Tread::default();
            let center = Vec3::new(3.0, 0.6, -5.0);
            assert_eq!(tread.travel(&belt_pose(x, center, 0.0)), 0.0);
            // Project the flipped left UV axis back onto chassis forward.
            let distance = tread.travel(&belt_pose(x, center, 0.1)) * x.signum();
            assert!((distance - x * 0.1).abs() < 0.0001);
        }
    }
}
