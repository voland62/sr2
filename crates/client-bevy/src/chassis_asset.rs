//! Native art iteration. Only the static, baked chassis subset of art/ASSET_SPEC.md.
use bevy::{
    asset::RenderAssetUsages, mesh::Indices, prelude::*, render::render_resource::PrimitiveTopology,
};
use sr2_protocol::{PLAYER_COLOR_PALETTE, player_color_rgb};

const MODEL: &str = "assets/models/chassis/lynx.glb";

pub fn load() -> Result<Vec<Mesh>, String> {
    let path = std::path::Path::new(MODEL);
    let path = if path.is_file() {
        path.to_owned()
    } else {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(path)
    };
    let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let glb = gltf::Gltf::from_slice(&bytes).map_err(|e| e.to_string())?;
    let blob = glb.blob.as_deref().ok_or("missing binary buffer")?;
    let mut primitives = glb.meshes().flat_map(|m| m.primitives());
    let p = primitives.next().ok_or("empty model")?;
    if primitives.next().is_some() || p.mode() != gltf::mesh::Mode::Triangles {
        return Err("expected one triangle primitive".into());
    }
    let reader = p.reader(|b| (b.index() == 0).then_some(blob));
    let positions: Vec<_> = reader.read_positions().ok_or("positions")?.collect();
    let normals: Vec<_> = reader.read_normals().ok_or("normals")?.collect();
    let colors: Vec<_> = reader
        .read_colors(0)
        .ok_or("COLOR_0")?
        .into_rgba_f32()
        .collect();
    let indices: Vec<_> = reader.read_indices().ok_or("indices")?.into_u32().collect();
    if positions.len() != normals.len()
        || positions.len() != colors.len()
        || indices.is_empty()
        || indices.len() % 3 != 0
        || indices.iter().any(|&i| i as usize >= positions.len())
    {
        return Err("invalid vertex or index count".into());
    }
    let mut base = Mesh::new(
        PrimitiveTopology::TriangleList,
        RenderAssetUsages::RENDER_WORLD,
    );
    base.insert_attribute(Mesh::ATTRIBUTE_POSITION, positions);
    base.insert_attribute(Mesh::ATTRIBUTE_NORMAL, normals);
    base.insert_indices(Indices::U32(indices));
    Ok((0..PLAYER_COLOR_PALETTE.len())
        .map(|idx| {
            let [r, g, b] = player_color_rgb(idx as u8);
            let team = Color::srgb(r, g, b).to_linear();
            let tinted: Vec<_> = colors
                .iter()
                .map(|&[r, g, b, a]| {
                    if r > 0.0 && g == 0.0 && b == 0.0 {
                        [team.red * r, team.green * r, team.blue * r, a]
                    } else {
                        [r, g, b, a]
                    }
                })
                .collect();
            let mut mesh = base.clone();
            mesh.insert_attribute(Mesh::ATTRIBUTE_COLOR, tinted);
            mesh
        })
        .collect())
}
