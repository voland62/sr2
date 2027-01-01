"""Export the edited Lynx scene without saving over the artist's .blend."""
from pathlib import Path
import bpy

model = bpy.context.scene.objects["Lynx"]
bpy.ops.object.select_all(action="DESELECT")
model.select_set(True)
bpy.context.view_layer.objects.active = model
mesh = model.data
mesh.color_attributes.active_color = mesh.color_attributes["Paint"]
mesh.color_attributes.render_color_index = mesh.color_attributes.find("Paint")
# Exclude the secondary preview palette even if Blender chooses to export all layers.
if "Preview" in mesh.color_attributes:
    mesh.color_attributes.remove(mesh.color_attributes["Preview"])
if model.parent or model.matrix_world != model.matrix_world.Identity(4):
    raise ValueError("Apply transforms and detach parents before exporting Lynx")
if model.modifiers:
    raise ValueError("Apply modifiers before exporting Lynx")
for axis, half in enumerate((0.6, 0.6, 0.3)):
    coords = [v.co[axis] for v in mesh.vertices]
    if abs(min(coords) + half) > 0.001 or abs(max(coords) - half) > 0.001:
        raise ValueError(f"Axis {axis} outside chassis spec: {min(coords)}..{max(coords)}")
if len(mesh.loop_triangles) > 6000:
    raise ValueError("Lynx exceeds the 6000 triangle budget")
dest = Path(__file__).resolve().parents[2] / "assets/models/chassis/lynx.glb"
dest.parent.mkdir(parents=True, exist_ok=True)
result = bpy.ops.export_scene.gltf(
    filepath=str(dest), use_selection=True, export_format="GLB", export_materials="NONE",
    export_vertex_color="ACTIVE", export_active_vertex_color_when_no_material=True,
    export_texcoords=False, export_animations=False, export_yup=True)
if "FINISHED" not in result:
    raise RuntimeError("GLB export failed")
