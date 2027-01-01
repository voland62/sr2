"""Run blender -b --factory-startup -t 2 --python-exit-code 1 --python art/blender/chassis/lynx_low.py"""
from math import cos, sin, pi, dist
from pathlib import Path

import bpy
import numpy as np
from mathutils import Vector
from mathutils.bvhtree import BVHTree

source = Path(__file__).resolve()
root = source.parents[3]
atlas_path = source.with_name('lynx_atlas.png')
shoe_path = root / 'assets/textures/track-shoe.png'
size = 512
# Pixel rectangles, origin at lower left. Gutters are filled during projection.
tiles = {
    'drive': (6, 6, 136, 136), 'idler': (154, 6, 108, 108),
    'vent': (275, 6, 228, 104), 'tail': (6, 155, 150, 70),
    'head': (168, 155, 138, 70), 'grille': (6, 237, 270, 82),
    'lamps': (6, 331, 270, 64), 'hooks': (6, 407, 270, 94),
    'mount': (289, 290, 213, 213),
}
swatches = {
    'shadow': (.009,.013,.019), 'rubber': (.029,.037,.045),
    'rim': (.095,.125,.15), 'steel': (.31,.38,.43),
    'armor': (.11,.15,.19), 'stripe': (.8,.86,.83),
    'paint': (.86,)*3, 'trim': (.52,)*3,
}
for i, name in enumerate(swatches):
    tiles[name] = (324 + i%4*46, 144 + i//4*52, 32, 36)


def uv(name, u, v):
    x,y,w,h = tiles[name]
    return ((x+u*w)/size, (y+v*h)/size)


class Part:
    def __init__(self, name):
        self.name = name
        self.vertices, self.faces, self.surfaces = [], [], []

    def ring(self, points):
        start = len(self.vertices)
        self.vertices.extend(points)
        return list(range(start, len(self.vertices)))

    def face(self, indices, tile, coords=None):
        self.faces.append(indices)
        if tile == 'shoe':
            self.surfaces.append((shoe, coords))
            return
        material = team if tile in ('paint','trim') else metal
        if coords is None:
            n = len(indices)
            coords = [(.5+.45*cos(i*2*pi/n), .5+.45*sin(i*2*pi/n)) for i in range(n)]
        self.surfaces.append((material, [uv(tile,*p) for p in coords]))

    def join(self, a, b, tile, labels=None):
        for i in range(len(a)):
            j = (i+1)%len(a)
            name = (labels or {}).get(i, tile)
            self.face([a[i],a[j],b[j],b[i]], name, [(0,0),(1,0),(1,1),(0,1)])

    def plate(self, x, y, a, b, d, z):
        return self.ring([(x+i,y+j,z) for i,j in [
            (-a+d,-b),(a-d,-b),(a,-b+d),(a,b-d),
            (a-d,b),(-a+d,b),(-a,b-d),(-a,-b+d)]])

    def mesh(self):
        mesh = bpy.data.meshes.new(self.name)
        mesh.from_pydata(self.vertices, [], self.faces)
        mesh.update()
        layer = mesh.uv_layers.new()
        for poly, (mat, coords) in zip(mesh.polygons, self.surfaces):
            if mat.name not in mesh.materials:
                mesh.materials.append(mat)
            poly.material_index = mesh.materials.find(mat.name)
            for index, coord in zip(poly.loop_indices, coords):
                layer.data[index].uv = coord
        assert not mesh.validate()
        mesh.calc_loop_triangles()
        return mesh


def belt_mesh():
    part = Part('Track')
    # The UV seam is on the ground. Compensate for glTF's inverted V on export.
    def path(r):
        return [(s*.37+r*cos(t)/cos(pi/14), -.07+r*sin(t))
                for s in (1,-1) for i in range(8)
                for t in [(i/7-.5)*pi+(0 if s==1 else pi)]]

    outline = path(.23)
    inside, outside = [part.ring([(x,y,z) for y,z in outline]) for x in (-.145,.145)]
    inset = part.ring([(.093,y,z) for y,z in path(.165)])
    lengths = [dist(p,q) for p,q in zip(outline, outline[1:]+outline[:1])]
    v = 0
    for i,length in enumerate(lengths):
        j = (i+1)%len(lengths)
        end = v + 30*length/sum(lengths)
        part.face([inside[i],inside[j],outside[j],outside[i]], 'shoe',
                  [(0,1-v),(0,1-end),(1,1-end),(1,1-v)])
        v = end
    part.join(outside, inset, 'rubber')
    part.face(inside[::-1], 'shadow')
    part.face(inset, 'shadow')
    return part.mesh()


def wheel_mesh(large):
    part = Part('Drive' if large else 'Idler')
    n, r, name = (10,.15,'drive') if large else (8,.116,'idler')
    unit = [(cos((i+.5)*2*pi/n),sin((i+.5)*2*pi/n)) for i in range(n)]
    # Open backs end inside the belt.
    base, cap = [part.ring([(x,y*radius,z*radius) for y,z in unit])
                 for x,radius in ((.54,r),(.587,r-.012))]
    part.join(base, cap, 'rim')
    part.face(cap,name,[(.5+.5*y,.5+.5*z) for y,z in unit])
    return part.mesh()


def fender_mesh():
    part = Part('Fender')
    bottom = part.plate(0,0,.15,.46,.05,.143)
    mid = part.plate(0,0,.15,.46,.05,.216)
    top = part.plate(0,0,.107,.417,.028,.269)
    part.face(bottom[::-1], 'rubber')
    part.join(bottom, mid, 'trim', {4:'head'})
    part.join(mid, top, 'paint')
    part.face(top, 'paint')
    for y,w,h,name in [(-.182,.16,.349,'vent'),(.211,.214,.045,'stripe'),(.304,.214,.091,'stripe')]:
        part.face(part.ring([(i*w/2,y+j*h/2,.270) for i,j in [(-1,-1),(1,-1),(1,1),(-1,1)]]),
                  name, [(0,1),(0,0),(1,0),(1,1)])
    base, glass = [part.ring([(i*.102,y,.187+j*.036)
                              for i,j in [(-1,-1),(1,-1),(1,1),(-1,1)]])
                   for y in (-.457,-.495)]
    part.join(base, glass, 'shadow')
    part.face(glass,'tail',[(0,0),(1,0),(1,1),(0,1)])
    return part.mesh()


def hull_mesh():
    part = Part('Hull')
    base = part.plate(0,0,.285,.43,.074,-.161)
    skirt = part.plate(0,0,.327,.535,.067,.061)
    mid = part.plate(0,0,.322,.55,.079,.181)
    deck = part.plate(0,0,.259,.485,.046,.246)
    part.face(base[::-1], 'rubber')
    part.join(base,skirt,'armor',{0:'hooks'})
    part.join(skirt,mid,'trim',{0:'grille',4:'lamps'})
    part.join(mid,deck,'trim')
    part.face(deck,'rubber')
    unit = [(cos((i+.5)*pi/6),sin((i+.5)*pi/6)) for i in range(12)]
    a,b = [part.ring([(x*r,y*r,z) for x,y in unit]) for z,r in ((.245,.26),(.3,.25))]
    part.join(a,b,'steel')
    part.face(b,'mount',[(.5+.5*x,.5+.5*y) for x,y in unit])
    return part.mesh()


def instance(mesh, location=(0,0,0), side=1):
    obj = bpy.data.objects.new(mesh.name, mesh)
    scene.collection.objects.link(obj)
    obj.location = location
    obj.rotation_euler.z = pi if side < 0 else 0
    obj.select_set(True)
    return obj


def bake_atlas():
    """Orthographic color and relief projection from the original disconnected solids."""
    bpy.ops.wm.open_mainfile(filepath=str(source.with_name('lynx.blend')))
    mesh = bpy.data.objects['Lynx'].data
    colors = mesh.color_attributes['Paint'].data
    vertices = [v.co.copy() for v in mesh.vertices]
    neighbors = [[] for _ in vertices]
    for edge in mesh.edges:
        a,b = edge.vertices
        neighbors[a].append(b)
        neighbors[b].append(a)
    ids = {}
    count = 0
    for i in range(len(vertices)):
        if i in ids:
            continue
        pending = [i]
        while pending:
            vertex = pending.pop()
            if vertex not in ids:
                ids[vertex] = count
                pending.extend(neighbors[vertex])
        count += 1
    # See track() in lynx.py. Ignore the belt and all 42 pairs of shoe solids.
    assert count == 2*119 + 17, count
    right, body = 119, 238
    pixels = np.zeros((size,size,4),dtype=np.float32)
    pixels[:,:,:3] = swatches['shadow']
    pixels[:,:,3] = 1

    def fill(name, rgb):
        x,y,w,h = tiles[name]
        field = np.broadcast_to(rgb,(h,w,3))
        pixels[y-5:y+h+5,x-5:x+w+5,:3] = np.pad(field,((5,5),(5,5),(0,0)),mode='edge')

    def project(name, parts, center, u, v, background):
        polys = [p for p in mesh.polygons if ids[p.vertices[0]] in parts]
        tree = BVHTree.FromPolygons(vertices,[p.vertices[:] for p in polys])
        palette = []
        for p in polys:
            r,g,b,_ = colors[p.vertices[0]].color
            # The team paint lives on the low mesh. Keep baked hub hardware neutral.
            palette.append(swatches['steel'] if g==b==0 else (r,g,b))
        u,v = Vector(u),Vector(v)
        normal = u.cross(v).normalized()
        origin = Vector(center) + normal - (u+v)*.5
        _,_,w,h = tiles[name]
        rgb = np.empty((h*2,w*2,3))
        rgb[:] = swatches[background]
        depth = np.zeros((h*2,w*2))
        light = (normal + .45*v.normalized() - .3*u.normalized()).normalized()
        for j in range(2*h):
            start = origin + v*((j+.5)/(2*h))
            for i in range(2*w):
                _, n, index, distance = tree.ray_cast(start + u*((i+.5)/(2*w)), -normal)
                if index is not None:
                    rgb[j,i] = palette[index]
                    rgb[j,i] *= .65 + .4*n.dot(light)
                    depth[j,i] = 1-distance
        # Shallow recess shadows and bright cut edges derived from the high-poly depth.
        relief = np.zeros_like(depth)
        for step in (2,5,10):
            pad = np.pad(depth,step,mode='edge')
            for a,b in ((-step,0),(step,0),(0,step),(0,-step)):
                adjacent = pad[step+a:step+a+2*h,step+b:step+b+2*w]
                relief += np.clip((depth-adjacent)*125,-1,.45)
        rgb *= (1+.12*relief[:,:,None])
        fill(name,rgb.reshape(h,2,w,2,3).mean(axis=(1,3)))

    for name, color in swatches.items():
        fill(name,color)
    for name, start, y,z,d in [('drive',85,-.37,-.07,.277),('idler',89,-.124,-.105,.207)]:
        project(name,range(right+start,right+start+4),(.54,y,z),(0,d,0),(0,0,d),'rim')
    project('vent',range(right+104,right+110),(.45,-.182,.266),(0,.349,0),(-.16,0,0),'shadow')
    project('tail',range(right+114,right+117),(.45,-.457,.187),(.204,0,0),(0,0,.072),'shadow')
    project('head',range(right+117,right+119),(.45,.444,.18),(-.20,0,0),(0,0,.073),'shadow')
    project('grille',[body+i for i in (5,6,7,8,9,13)],(0,-.53,.128),(.497,0,0),(0,0,.123),'shadow')
    project('lamps',[body+12,body+16],(0,.54,.128),(-.497,0,0),(0,0,.123),'rim')
    project('hooks',[body+i for i in (10,11,14,15)],(0,-.46,-.05),(.54,0,0),(0,0,.222),'armor')
    project('mount',[body+3,body+4],(0,0,.25),(.521,0,0),(0,.521,0),'steel')
    image = bpy.data.images.new('Lynx Atlas',size,size,alpha=False,float_buffer=False)
    # Blender stores byte textures in sRGB, whereas Paint is scene-linear.
    pixels = np.where(pixels <= .0031308, 12.92*pixels, 1.055*np.maximum(pixels,0)**(1/2.4)-.055)
    image.pixels.foreach_set(pixels.ravel())
    image.filepath_raw = str(atlas_path)
    image.file_format = 'PNG'
    image.save()


def material(name, image, tint=(1.,1.,1.,1.)):
    mat = bpy.data.materials.new(name)
    if not mat.node_tree:
        mat.use_nodes = True
    mat.use_backface_culling = True
    nodes = mat.node_tree.nodes
    link = mat.node_tree.links.new
    bsdf = nodes.get('Principled BSDF')
    bsdf.inputs['Metallic'].default_value = .29
    bsdf.inputs['Roughness'].default_value = .44
    tex = nodes.new('ShaderNodeTexImage')
    tex.image = image
    tex.extension = 'REPEAT'
    tex.location = (-660,300)
    color = tex.outputs['Color']
    if name == 'Team':
        mix = nodes.new('ShaderNodeMix')
        mix.data_type = 'RGBA'
        mix.blend_type = 'MULTIPLY'
        mix.inputs[0].default_value = 1
        mix.inputs[7].default_value = tint
        mix.location = (-340,300)
        link(color,mix.inputs[6])
        color = mix.outputs[2]
    link(color,bsdf.inputs['Base Color'])
    return mat


bake_atlas()
bpy.ops.wm.read_factory_settings(use_empty=True)
bpy.context.preferences.filepaths.save_version = 0
scene = bpy.context.scene
atlas = bpy.data.images.load(str(atlas_path))
metal = material('Armor',atlas)
team = material('Team',atlas,(.015,.61,.58,1.))
shoe = material('Tread',bpy.data.images.load(str(shoe_path)))
hull = instance(hull_mesh())
belt, fender = belt_mesh(), fender_mesh()
drive, idler = wheel_mesh(True), wheel_mesh(False)
for side in (-1,1):
    instance(belt,(side*.45,0,0),side)
    instance(fender,(side*.45,0,0))
    for sign in (-1,1):
        instance(drive,(0,sign*.37,-.07),side)
        instance(idler,(0,sign*.124,-.105),side)
bpy.context.view_layer.objects.active = hull
bpy.context.view_layer.update()
objects = bpy.context.selected_objects
triangles = sum(len(obj.data.loop_triangles) for obj in objects)
print('Triangles:',triangles,flush=True)
assert triangles <= 600
bounds = np.array([obj.matrix_world @ v.co for obj in objects for v in obj.data.vertices])
assert np.allclose(np.ptp(bounds,axis=0),[1.2,1.2,.6])
bpy.ops.export_scene.gltf(filepath=str(root/'assets/models/chassis/lynx_low.glb'),
    use_selection=True, export_format='GLB', export_animations=False, export_yup=True)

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
scene.cycles.samples = 6
scene.cycles.max_bounces = 4
scene.cycles.use_denoising = True
scene.render.resolution_x, scene.render.resolution_y = 1200,900
scene.render.filepath = '//../../previews/lynx_low.png'
bpy.ops.object.select_all(action='DESELECT')
for obj in objects:
    obj.select_set(True)
bpy.context.view_layer.objects.active = hull
bpy.ops.wm.save_as_mainfile(filepath=str(Path(__file__).with_suffix('.blend')))
bpy.ops.render.render(write_still=True)
