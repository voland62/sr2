"""Export only the five linked mesh families in the edited game scene."""
from pathlib import Path
import bpy

families = {"Track", "Fender", "Hull", "Drive", "Idler"}
objects = [o for o in bpy.context.scene.objects if o.type == 'MESH' and o.data.name in families]
if {o.data.name for o in objects} != families:
    raise ValueError("Missing Lynx mesh family")
if any(o.parent or o.modifiers or o.matrix_world.to_3x3().determinant() <= 0 for o in objects):
    raise ValueError("Expected flat static nodes with positive determinant")
if sum(len(o.data.loop_triangles) for o in objects) > 600:
    raise ValueError("Lynx exceeds 600 triangles including instances")
coords = [o.matrix_world @ v.co for o in objects for v in o.data.vertices]
for axis, half in enumerate((.6, .6, .3)):
    values = [v[axis] for v in coords]
    if abs(min(values) + half) > .001 or abs(max(values) - half) > .001:
        raise ValueError(f"Axis {axis} outside chassis spec")
bpy.ops.object.select_all(action='DESELECT')
for obj in objects:
    obj.select_set(True)
bpy.context.view_layer.objects.active = objects[0]
dest = Path(__file__).resolve().parents[2] / "assets/models/chassis/lynx_low.glb"
dest.parent.mkdir(parents=True, exist_ok=True)
if 'FINISHED' not in bpy.ops.export_scene.gltf(
    filepath=str(dest), use_selection=True, export_format='GLB', export_animations=False, export_yup=True):
    raise RuntimeError("GLB export failed")
