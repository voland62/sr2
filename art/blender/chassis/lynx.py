"""Regenerate Lynx with blender --background --factory-startup -t 2 --python-exit-code 1 --python art/blender/chassis/lynx.py"""
from math import cos, sin, pi
from pathlib import Path

import bpy
import bmesh
from mathutils import Vector

root = Path(__file__).resolve().parents[3]
(root / "assets/models/chassis").mkdir(parents=True, exist_ok=True)
(root / "art/previews").mkdir(parents=True, exist_ok=True)
bpy.ops.wm.read_factory_settings(use_empty=True)
bpy.context.preferences.filepaths.save_version = 0
scene = bpy.context.scene
points, faces, colors = [], [], []

black = (.012, .018, .025)
tire = (.032, .042, .055)
pad = (.075, .09, .11)
gunmetal = (.11, .15, .19)
steel = (.31, .38, .43)
bone = (.8, .86, .83)
orange = (1., .32, .02)
team = (.86, 0., 0.)
trim = (.52, 0., 0.)


def loft(rings, color):
    n = len(rings[0])
    start = len(points)
    for ring in rings:
        points.extend(ring)
        colors.extend([(*color, 1.)] * n)
    end = len(points) - n
    faces.append(tuple(reversed(range(start, start+n))))
    for a in range(start, end, n):
        for i in range(n):
            j = (i+1) % n
            faces.append((a+i, a+j, a+j+n, a+i+n))
    faces.append(tuple(range(end, end+n)))


def box(x, y, z, width, length, height, color, angle=0):
    c, s = cos(angle), sin(angle)
    loft([[(x+i*width/2, y+j*length*c/2-k*height*s/2, z+j*length*s/2+k*height*c/2)
           for i, j in [(-1,-1), (1,-1), (1,1), (-1,1)]] for k in (-1,1)], color)


def plate(x, y, width, length, cut, layers, color):
    rings = []
    for z, inset in layers:
        a, b = width/2-inset, length/2-inset
        d = cut-inset*.5
        rings.append([(x+i, y+j, z) for i,j in [
            (-a+d,-b), (a-d,-b), (a,-b+d), (a,b-d),
            (a-d,b), (-a+d,b), (-a,b-d), (-a,-b+d)]])
    loft(rings, color)


def disc(y, z, profile, color, count=12, side=1):
    angles = [(i+.5)*2*pi/count for i in range(count)]
    if side:
        loft([[(side*a, y+r*cos(t), z+r*sin(t)) for t in angles] for a,r in profile], color)
    else:
        loft([[(r*cos(t), y+r*sin(t), a) for t in angles] for a,r in profile], color)


def track(side):
    x = side*.45
    arc = 10
    radius = .20
    # A continuous dark belt fills the seams between individual shoes.
    outline = [(.37*sign+.19*cos(t), -.07+.19*sin(t))
               for sign in (1,-1) for i in range(arc+1)
               for t in [(i/arc-.5)*pi+(0 if sign==1 else pi)]]
    loft([[(x+d,y,z) for y,z in outline] for d in (-.104,.104)], black)
    for sign in (1,-1):
        steps = [((i-5)*.74/11, -.07+sign*radius, 0 if sign==1 else pi)
                 for i in range(11)]
        steps.extend((sign*(.37+radius*cos(t)), -.07+sign*radius*sin(t),
                      t-pi/2+(0 if sign==1 else pi))
                     for i in range(arc) for t in [((i+.5)/arc-.5)*pi])
        for y,z,t in steps:
            box(x, y+.008*sin(t), z-.008*cos(t), .29,.058,.044, tire,t)
            box(x, y-.022*sin(t), z+.022*cos(t), .243,.034,.016, pad,t)

    for i,y in enumerate([-.37,-.124,.124,.37]):
        outer = i in (0,3)
        z = -.07 if outer else -.105
        r = .148 if outer else .113
        disc(y,z,[(.54,r),(.567,r),(.578,r-.014)], gunmetal,14,side)
        disc(y,z,[(.576,.76*r),(.58,.76*r)], black,12,side)
        disc(y,z,[(.579,.59*r),(.589,.53*r)], steel if outer else pad,10,side)
        disc(y,z,[(.587,.33*r),(.6,.29*r)], trim if outer else steel,6,side)
    box(x,0,.052,.257,.56,.073, gunmetal)
    plate(x,0,.30,.94,.05,[(.106,.026),(.167,0),(.195,0)], tire)
    plate(x,0,.30,.92,.05,[(.173,0),(.216,0),(.269,.043)], team)
    # Split rail, recessed service vents and recognition bars.
    plate(x,-.182,.16,.349,.025,[(.266,0),(.276,.008)], black)
    for i in range(5):
        box(x,-.31+i*.064,.278,.128,.031,.018, gunmetal,-.22)
    for center,width in [(.211,.045),(.304,.091)]:
        box(x,center,.27,.215,width,.004, bone)
    for y in (-.3,.3):
        box(side*.599,y,.191,.002,.09,.027, trim)
    box(x,-.465,.187,.204,.039,.072,black)
    box(x,-.488,.187,.162,.015,.046,(1.,.045,.009))
    box(x,-.497,.194,.137,.004,.014,orange)
    box(x,.463,.187,.168,.032,.065,gunmetal)
    box(x,.482,.187,.12,.012,.038,bone)


for side in (-1,1):
    track(side)
plate(0,0,.73,1.02,.114,[(-.161,.08),(-.063,0),(.108,0)],gunmetal)
plate(0,0,.644,1.096,.079,[(.035,.044),(.106,0),(.181,0),(.242,.063)],trim)
plate(0,0,.584,.8,.089,[(.226,0),(.257,.025)],tire)
disc(0,0,[(.25,.26),(.278,.26)],steel,24,0)
disc(0,0,[(.276,.244),(.293,.244),(.3,.233)],gunmetal,24,0)
box(0,-.544,.134,.406,.038,.115,black)
for i in range(3):
    box(0,-.563,.1+i*.035,.371,.026,.016, pad,-.32)
for side in (-1,1):
    box(side*.227,-.549,.134,.034,.018,.092,orange)
    box(side*.203,-.506,-.015,.125,.068,.067,tire)
    box(side*.203,-.543,-.015,.076,.018,.031,steel)
    box(side*.14,.548,.135,.135,.012,.032,bone)

mesh = bpy.data.meshes.new("Lynx")
mesh.from_pydata(points, [], faces)
mesh.update()
bm = bmesh.new()
bm.from_mesh(mesh)
bmesh.ops.recalc_face_normals(bm, faces=list(bm.faces))
bm.to_mesh(mesh)
bm.free()
mesh.calc_loop_triangles()
print('Triangles',len(mesh.loop_triangles),flush=True)
assert len(mesh.loop_triangles) <= 6000
attr = mesh.color_attributes.new(name='Paint',type='FLOAT_COLOR',domain='POINT')
for value, color in zip(attr.data,colors):
    value.color = color
model = bpy.data.objects.new("Lynx", mesh)
scene.collection.objects.link(model)
model.select_set(True)
bpy.context.view_layer.objects.active = model
bpy.ops.export_scene.gltf(filepath=str(root/'assets/models/chassis/lynx.glb'),
    use_selection=True, export_format='GLB', export_materials='NONE',
    export_vertex_color='ACTIVE', export_active_vertex_color_when_no_material=True,
    export_texcoords=False, export_animations=False, export_yup=True)

# Preview material leaves the exported team mask intact.
preview = mesh.color_attributes.new(name='Preview',type='FLOAT_COLOR',domain='POINT')
for value, (r,g,b,a) in zip(preview.data, colors):
    value.color = (.015*r,.61*r,.58*r,a) if g==b==0 else (r,g,b,a)
mat = bpy.data.materials.new("Lynx • turquoise")
mat.use_nodes = True
bsdf = mat.node_tree.nodes.get('Principled BSDF')
bsdf.inputs['Metallic'].default_value = .32
bsdf.inputs['Roughness'].default_value = .36
paint = mat.node_tree.nodes.new('ShaderNodeVertexColor')
paint.layer_name = 'Preview'
paint.location = (-450,300)
mat.node_tree.links.new(paint.outputs['Color'],bsdf.inputs['Base Color'])
mesh.materials.append(mat)
bpy.ops.mesh.primitive_plane_add(size=200, location=(0,0,-.301))
floor = bpy.data.materials.new('Slate')
floor.diffuse_color = (.068,.082,.103,1)
bpy.context.object.data.materials.append(floor)
scene.world = bpy.data.worlds.new('Studio')
scene.world.color = (.27,.31,.38)
for pos, power, size, color in [
    ((-2,-3,4),440,3,(1,.91,.8)), ((3,-1,2),200,2,(.69,.84,1)), ((0,3,3),520,2,(.7,.91,1))]:
    bpy.ops.object.light_add(type='AREA',location=pos)
    lamp = bpy.context.object
    lamp.rotation_euler = (-Vector(pos)).to_track_quat('-Z','Y').to_euler()
    lamp.data.energy, lamp.data.size, lamp.data.color = power,size,color
bpy.ops.object.camera_add(location=(2.6,-3.65,2.22))
cam = scene.camera = bpy.context.object
cam.rotation_euler = (-cam.location).to_track_quat('-Z','Y').to_euler()
cam.data.lens = 89
scene.render.engine = 'CYCLES'
scene.cycles.samples = 12
scene.cycles.use_denoising = True
scene.render.resolution_x, scene.render.resolution_y = 1200,900
scene.render.filepath = '//../../previews/lynx.png'
bpy.ops.object.select_all(action='DESELECT')
model.select_set(True)
bpy.context.view_layer.objects.active = model
bpy.ops.wm.save_as_mainfile(filepath=str(Path(__file__).with_suffix('.blend')))
bpy.ops.render.render(write_still=True)
