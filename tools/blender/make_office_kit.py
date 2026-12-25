"""
生成 3D 办公室看板用的模型套件（office-kit.glb）。

设计约定，改模型前先读：
  1. 单位是米。桌面 0.74 高，角色 1.6 高 —— 全程真人尺度，前端不要再缩放。
  2. 每个部件都是**独立顶层对象**，原点在**底面中心**（世界原点 0,0,0），
     这样前端 `position={[x,0,z]}` 就等于"把这个东西放在地上这个位置"。
  3. 角色正面朝 Blender 的 -Y。glTF 导出后 -Y → +Z，也就是朝 Three.js 的 +Z，
     即默认相机方向。**角色不需要前端再转 180°**。
  4. 显示器屏幕是 `monitor` 的子对象，名字固定为 `screen`，
     前端靠这个节点名单独染色（屏幕是该工位状态的第二个信号点）。
  5. 材质名统一 `m_*`，前端要复制的（角色、屏幕）材质名写死在这两处。

用法（headless，不弹窗）：
  blender.exe -b --factory-startup -P tools/blender/make_office_kit.py
"""
import bpy
import math
import os

OUT_DIR = os.path.join(os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))), "web", "public", "models")
OUT = os.path.join(OUT_DIR, "office-kit.glb")

# 必须在**任何** bpy.data 引用之前清场。
# read_factory_settings 会把已建的对象/材质全部销毁，先建材质后重置的话，
# 拿到的是一堆 StructRNA 已失效的壳子，报 "StructRNA of type Material has been removed"。
bpy.ops.wm.read_factory_settings(use_empty=True)
bpy.context.scene.unit_settings.system = "METRIC"

# ---------------------------------------------------------------- 基础工具


def srgb(hexstr: str):
    """sRGB hex → 线性 RGB。glTF 的 baseColorFactor 是线性的，
    直接把 sRGB 数值塞进去会导致颜色整体偏亮、饱和度偏高。"""
    h = hexstr.lstrip("#")
    out = []
    for i in (0, 2, 4):
        c = int(h[i:i + 2], 16) / 255.0
        out.append(c / 12.92 if c <= 0.04045 else ((c + 0.055) / 1.055) ** 2.4)
    return tuple(out)


_MATS = {}


def mat(name, color, rough=0.62, metal=0.0, emit=None, emit_str=0.0):
    if name in _MATS:
        return _MATS[name]
    m = bpy.data.materials.new(name)
    m.use_nodes = True
    b = m.node_tree.nodes["Principled BSDF"]
    b.inputs["Base Color"].default_value = (*srgb(color), 1.0)
    b.inputs["Roughness"].default_value = rough
    b.inputs["Metallic"].default_value = metal
    if emit is not None:
        # 4.x 起叫 "Emission Color"；老版本叫 "Emission"。两个都试，免得换引擎就炸。
        for key in ("Emission Color", "Emission"):
            if key in b.inputs:
                b.inputs[key].default_value = (*srgb(emit), 1.0)
                break
        b.inputs["Emission Strength"].default_value = emit_str
    _MATS[name] = m
    return m


def _finish(o, material, smooth=False, bevel=0.0, seg=2):
    o.data.materials.append(material)
    if bevel > 0:
        md = o.modifiers.new("bev", "BEVEL")
        md.width = bevel
        md.segments = seg
        md.limit_method = "ANGLE"
        md.angle_limit = math.radians(50)
        bpy.ops.object.modifier_apply(modifier=md.name)
    if smooth:
        bpy.ops.object.shade_smooth()
    return o


def box(dims, loc, material, rot=(0, 0, 0), bevel=0.0, seg=2, smooth=False):
    bpy.ops.mesh.primitive_cube_add(size=1, location=loc, rotation=rot)
    o = bpy.context.object
    o.scale = dims
    bpy.ops.object.transform_apply(location=False, rotation=True, scale=True)
    return _finish(o, material, smooth=smooth, bevel=bevel, seg=seg)


def cyl(r, h, loc, material, rot=(0, 0, 0), verts=24, smooth=True):
    bpy.ops.mesh.primitive_cylinder_add(radius=r, depth=h, location=loc, rotation=rot, vertices=verts)
    return _finish(bpy.context.object, material, smooth=smooth)


def cone(r1, r2, h, loc, material, rot=(0, 0, 0), verts=28, smooth=True):
    bpy.ops.mesh.primitive_cone_add(
        radius1=r1, radius2=r2, depth=h, location=loc, rotation=rot, vertices=verts
    )
    return _finish(bpy.context.object, material, smooth=smooth)


def sph(r, loc, material, scale=(1, 1, 1), rot=(0, 0, 0)):
    # 函数名是 primitive_uv_sphere_add；Blender 5.x 起没有 primitive_sphere_add 这个别名
    bpy.ops.mesh.primitive_uv_sphere_add(radius=r, location=loc, rotation=rot, segments=20, ring_count=12)
    o = bpy.context.object
    o.scale = scale
    bpy.ops.object.transform_apply(location=False, rotation=True, scale=True)
    return _finish(o, material, smooth=True)


def torus(major, minor, loc, material, rot=(0, 0, 0)):
    bpy.ops.mesh.primitive_torus_add(
        major_radius=major, minor_radius=minor,
        major_segments=24, minor_segments=8,
        location=loc, rotation=rot,
    )
    return _finish(bpy.context.object, material, smooth=True)


def join(objs, name):
    """合并成一个对象，并把原点落到世界原点（= 部件底面中心）。"""
    bpy.ops.object.select_all(action="DESELECT")
    for o in objs:
        o.select_set(True)
    bpy.context.view_layer.objects.active = objs[0]
    bpy.ops.object.join()
    o = bpy.context.object
    o.name = name
    o.data.name = name + "_mesh"
    bpy.context.scene.cursor.location = (0, 0, 0)
    bpy.ops.object.origin_set(type="ORIGIN_CURSOR")
    return o


def parent_keep(child, parent):
    """保留世界位置地挂父子关系。直接 child.parent = parent 会让子对象跳位。"""
    child.parent = parent
    child.matrix_parent_inverse = parent.matrix_world.inverted()


# ---------------------------------------------------------------- 材质

M_WOOD = mat("m_wood", "#8a6242", rough=0.55)
M_WOOD_DARK = mat("m_wood_dark", "#4a3b2f", rough=0.6)
M_METAL = mat("m_metal", "#3c434f", rough=0.42, metal=0.75)
M_METAL_LIGHT = mat("m_metal_light", "#6a7484", rough=0.35, metal=0.7)
M_FABRIC = mat("m_fabric", "#2b313c", rough=0.9)
M_FABRIC_2 = mat("m_fabric_2", "#39414f", rough=0.9)
M_PLASTIC = mat("m_plastic", "#1b2029", rough=0.5)
M_PLASTIC_2 = mat("m_plastic_2", "#2a303b", rough=0.55)
# 屏幕必须有颗粒感：roughness 太低时点光源会在屏上打出一片白色镜面高光，
# 状态色完全被盖住（实测四个屏幕全变白）
M_SCREEN = mat("m_screen", "#132430", rough=0.62, emit="#2f9fd6", emit_str=0.9)
# 白板不能做成自发光白：它是场景里面积最大的一块浅色，
# 一亮点就把整个画面抢过去，人眼第一眼只能看到一大块空白。
M_WHITE = mat("m_white", "#a9b8c9", rough=0.55, emit="#93a5b8", emit_str=0.05)
M_WALL = mat("m_wall", "#243147", rough=0.92, emit="#16202f", emit_str=0.3)
M_TERRACOTTA = mat("m_terracotta", "#9c5f45", rough=0.75)
M_LEAF = mat("m_leaf", "#3f7a52", rough=0.8)
M_LEAF_2 = mat("m_leaf_2", "#4f8f5f", rough=0.8)
M_MUG = mat("m_mug", "#b8544a", rough=0.5)
M_AVATAR = mat("m_avatar", "#c2ccdc", rough=0.55, metal=0.1, emit="#93a3bb", emit_str=0.12)
M_LAMP = mat("m_lamp", "#e8eef8", rough=0.3, emit="#e2ebfa", emit_str=1.45)
M_RUG = mat("m_rug", "#3a4a60", rough=1.0)
M_HAIR = mat("m_hair", "#252b34", rough=0.7)
# 壁灯和顶灯共用一个材质时，壁灯在暗墙上会亮成霓虹管，单独压一档
M_BAR = mat("m_bar", "#93a8c0", rough=0.35, emit="#8ea6c4", emit_str=0.8)

BOOK_COLORS = ["#7d5b52", "#4f6b7a", "#6b6f4e", "#8a7a55", "#5a5570", "#7a4f57"]


# ---------------------------------------------------------------- 部件


def build_desk():
    """1.7 × 0.85, 台面高 0.74"""
    p = []
    p.append(box((1.70, 0.85, 0.05), (0, 0, 0.715), M_WOOD, bevel=0.006, smooth=False))
    # 前挡板：让桌子不是"四根棍顶一块板"
    p.append(box((1.56, 0.05, 0.20), (0, -0.38, 0.60), M_WOOD_DARK, bevel=0.004))
    for sx in (-1, 1):
        for sy in (-1, 1):
            p.append(box((0.055, 0.055, 0.69), (sx * 0.79, sy * 0.34, 0.345), M_METAL, bevel=0.004))
        # 侧横撑
        p.append(box((0.055, 0.68, 0.045), (sx * 0.79, 0, 0.10), M_METAL))
    # 桌下走线槽
    p.append(box((1.40, 0.12, 0.06), (0, 0.30, 0.60), M_PLASTIC_2))
    return join(p, "desk")


def build_chair():
    """0.5 座宽，靠背在 +Y 侧（也就是角色坐的方向朝 -Y / Three 的 +Z）"""
    p = []
    p.append(box((0.50, 0.48, 0.075), (0, 0, 0.445), M_FABRIC, bevel=0.022, seg=3))
    # 靠背做矮一点、窄一点，并和座面留出空隙：
    # 原来是一整块 0.5 米高的板，从背后看和显示器背板没区别，认不出是椅子
    p.append(box((0.44, 0.07, 0.42), (0, 0.225, 0.755), M_FABRIC_2, bevel=0.022, seg=3))
    p.append(box((0.05, 0.045, 0.26), (0, 0.215, 0.545), M_METAL))
    p.append(cyl(0.036, 0.30, (0, 0, 0.30), M_METAL_LIGHT, verts=16))
    p.append(cyl(0.075, 0.075, (0, 0, 0.135), M_METAL))
    # 五星脚简化为十字脚 + 四个小轮
    p.append(box((0.60, 0.07, 0.042), (0, 0, 0.088), M_METAL, bevel=0.012))
    p.append(box((0.07, 0.60, 0.042), (0, 0, 0.088), M_METAL, bevel=0.012))
    for sx in (-1, 1):
        for sy in (-1, 1):
            p.append(sph(0.042, (sx * 0.275, sy * 0.275, 0.042), M_PLASTIC))
    return join(p, "chair")


def build_monitor():
    """屏幕朝 -Y。screen 单独成对象，供前端单独染色。"""
    p = []
    p.append(box((0.30, 0.18, 0.020), (0, 0.02, 0.010), M_PLASTIC, bevel=0.006))
    p.append(box((0.05, 0.05, 0.20), (0, 0.045, 0.11), M_METAL))
    p.append(box((0.66, 0.035, 0.41), (0, 0, 0.415), M_PLASTIC, bevel=0.008))
    p.append(box((0.60, 0.004, 0.35), (0, 0.019, 0.415), M_PLASTIC_2))  # 背板装饰
    o = join(p, "monitor")

    bpy.ops.mesh.primitive_cube_add(size=1, location=(0, -0.020, 0.415))
    s = bpy.context.object
    s.scale = (0.615, 0.004, 0.365)
    bpy.ops.object.transform_apply(location=False, rotation=True, scale=True)
    s.name = "screen"
    s.data.name = "screen_mesh"
    _finish(s, M_SCREEN)
    bpy.context.scene.cursor.location = (0, 0, 0)
    bpy.ops.object.origin_set(type="ORIGIN_CURSOR")
    parent_keep(s, o)
    return o


def build_keyboard():
    p = [box((0.42, 0.145, 0.016), (0, 0, 0.008), M_PLASTIC, bevel=0.004, rot=(math.radians(3), 0, 0))]
    return join(p, "keyboard")


def build_mug():
    p = [cyl(0.042, 0.095, (0, 0, 0.0475), M_MUG, verts=20)]
    p.append(torus(0.036, 0.009, (0.048, 0, 0.052), M_MUG, rot=(math.pi / 2, 0, 0)))
    return join(p, "mug")


def build_plant():
    p = [cone(0.115, 0.145, 0.24, (0, 0, 0.12), M_TERRACOTTA)]
    p.append(cyl(0.128, 0.02, (0, 0, 0.235), M_WOOD_DARK, verts=24))
    # 叶子：一圈向外下垂的椭圆片
    for i in range(9):
        a = (i / 9) * math.tau
        r = 0.09 + (i % 3) * 0.03
        h = 0.34 + (i % 4) * 0.055
        p.append(
            sph(
                0.115,
                (math.cos(a) * r, math.sin(a) * r, h),
                M_LEAF if i % 2 == 0 else M_LEAF_2,
                scale=(1.0, 0.44, 0.30),
                rot=(math.radians(-22), 0, a),
            )
        )
    p.append(cyl(0.012, 0.30, (0, 0, 0.38), M_LEAF, verts=8))
    return join(p, "plant")


def build_shelf():
    p = []
    for sx in (-1, 1):
        p.append(box((0.04, 0.34, 1.86), (sx * 0.64, 0, 0.93), M_WOOD_DARK, bevel=0.004))
    p.append(box((1.32, 0.025, 1.86), (0, 0.165, 0.93), M_WOOD_DARK))
    levels = [0.02, 0.46, 0.90, 1.34, 1.78]
    for z in levels:
        p.append(box((1.28, 0.32, 0.032), (0, 0, z + 0.016), M_WOOD, bevel=0.003))
    # 书：固定"随机"，保证每次生成一致（随机数会导致每次导出 diff 不同）
    books = [
        (0.05, 0.20, 0.22, -0.44, 0),
        (0.045, 0.19, 0.26, -0.34, 0),
        (0.06, 0.22, 0.19, -0.24, 0),
        (0.05, 0.18, 0.24, 0.02, 0),
        (0.055, 0.21, 0.21, 0.13, 0),
        (0.05, 0.20, 0.28, 0.0, 1),
        (0.06, 0.19, 0.23, -0.30, 1),
        (0.05, 0.21, 0.20, -0.20, 1),
        (0.055, 0.20, 0.25, 0.30, 2),
        (0.05, 0.19, 0.22, 0.40, 2),
        (0.06, 0.22, 0.18, -0.05, 2),
        (0.05, 0.20, 0.27, 0.10, 3),
        (0.055, 0.18, 0.23, 0.21, 3),
        (0.05, 0.21, 0.20, -0.38, 3),
    ]
    for i, (w, d, h, x, lvl) in enumerate(books):
        base = levels[lvl] + 0.032
        p.append(
            box(
                (w, d, h),
                (x, 0.0, base + h / 2),
                mat(f"m_book{i}", BOOK_COLORS[i % len(BOOK_COLORS)], rough=0.85),
                bevel=0.003,
            )
        )
    return join(p, "shelf")


def build_wall():
    """12m 宽 3m 高，放在场景后方"""
    p = [box((12.0, 0.16, 3.0), (0, 0.08, 1.5), M_WALL)]
    p.append(box((12.0, 0.20, 0.10), (0, 0.02, 0.05), M_WOOD_DARK))  # 踢脚线
    p.append(box((12.0, 0.19, 0.02), (0, 0.03, 2.62), M_METAL))      # 顶部压条
    return join(p, "wall")


def build_board():
    """白板：挂在后墙，作为"主助理汇报区"的视觉锚点"""
    p = [box((2.30, 0.07, 1.34), (0, 0, 0.67), M_METAL, bevel=0.006)]
    p.append(box((2.20, 0.03, 1.24), (0, -0.03, 0.67), M_WHITE))
    p.append(box((2.20, 0.10, 0.035), (0, -0.09, 0.03), M_METAL))  # 笔槽
    return join(p, "board")


def build_light_panel():
    p = [box((1.30, 1.30, 0.06), (0, 0, 0.03), M_LAMP, bevel=0.01)]
    p.append(box((1.38, 1.38, 0.02), (0, 0, 0.07), M_METAL))
    return join(p, "lightPanel")


def build_server():
    """机柜：给场景一个"这是 AI 在干活"的道具锚点"""
    p = [box((0.62, 0.62, 1.62), (0, 0, 0.81), M_PLASTIC, bevel=0.008)]
    for i in range(7):
        z = 0.18 + i * 0.19
        p.append(box((0.56, 0.02, 0.11), (0, -0.31, z), M_PLASTIC_2))
        p.append(
            box(
                (0.035, 0.012, 0.035),
                (-0.24, -0.322, z),
                mat(f"m_led{i}", "#3fd2a0" if i % 3 else "#e2b23c", rough=0.2, emit="#4fe0ac" if i % 3 else "#f0c04a", emit_str=2.2),
            )
        )
    p.append(box((0.66, 0.66, 0.04), (0, 0, 1.63), M_METAL))
    return join(p, "server")


def build_light_bar():
    """壁灯竖条：挂墙上用。暗墙面积太大，需要一点竖向节奏"""
    p = [box((0.09, 0.06, 2.40), (0, 0, 1.20), M_BAR, bevel=0.008)]
    p.append(box((0.13, 0.04, 2.48), (0, 0.04, 1.24), M_METAL))
    return join(p, "lightBar")


def build_rug():
    p = [box((8.6, 2.7, 0.012), (0, 0, 0.006), M_RUG, bevel=0.004)]
    return join(p, "rug")


def build_avatar():
    """低模角色，正面朝 -Y。

    只有**上衣**用 m_avatar（前端按状态染这一块），皮肤/头发/裤子/鞋都是固定色。
    第一版全身一个材质，结果四个人像四根白色棋子 —— 单体染色能表达状态，
    但没有第二层颜色对比，人眼就认不出这是"人"。
    """
    m_skin = mat("m_skin", "#d9b190", rough=0.72)
    m_pants = mat("m_pants", "#333b4b", rough=0.86)
    m_shoe = mat("m_shoe", "#1d222b", rough=0.6)

    p = []
    # 腿 + 鞋
    for sx in (-1, 1):
        p.append(cyl(0.062, 0.60, (sx * 0.085, 0, 0.30), m_pants, verts=14))
        p.append(box((0.13, 0.23, 0.055), (sx * 0.085, -0.035, 0.028), m_shoe, bevel=0.02, smooth=True))
    # 髋
    p.append(box((0.30, 0.20, 0.13), (0, 0, 0.625), m_pants, bevel=0.03, seg=3, smooth=True))
    # 上衣（躯干 + 肩 + 袖）
    p.append(cone(0.163, 0.218, 0.54, (0, 0, 0.96), M_AVATAR, verts=20))
    p.append(sph(0.216, (0, 0, 1.205), M_AVATAR, scale=(1.0, 0.76, 0.42)))
    for sx in (-1, 1):
        p.append(cyl(0.047, 0.44, (sx * 0.245, 0, 0.995), M_AVATAR, rot=(0, math.radians(sx * 8), 0), verts=12))
        # 手
        p.append(sph(0.052, (sx * 0.278, 0, 0.775), m_skin, scale=(0.9, 0.85, 1.05)))
    # 脖子 + 头 + 头发
    p.append(cyl(0.055, 0.10, (0, 0, 1.278), m_skin, verts=12))
    p.append(sph(0.132, (0, 0, 1.40), m_skin, scale=(0.94, 0.92, 1.05)))
    p.append(sph(0.142, (0, 0.006, 1.455), M_HAIR, scale=(1.0, 1.0, 0.82)))
    # 面朝方向的小凸起（鼻），没有五官的低模最容易看错朝向
    p.append(sph(0.028, (0, -0.125, 1.385), m_skin, scale=(0.9, 0.9, 0.9)))
    return join(p, "avatar")


# ---------------------------------------------------------------- 主流程


def main():
    os.makedirs(OUT_DIR, exist_ok=True)

    parts = {
        "desk": build_desk,
        "chair": build_chair,
        "monitor": build_monitor,
        "keyboard": build_keyboard,
        "mug": build_mug,
        "plant": build_plant,
        "shelf": build_shelf,
        "wall": build_wall,
        "board": build_board,
        "lightPanel": build_light_panel,
        "lightBar": build_light_bar,
        "server": build_server,
        "rug": build_rug,
        "avatar": build_avatar,
    }
    report = []
    for name, fn in parts.items():
        o = fn()
        assert o.name == name, f"对象名不符: {o.name} != {name}"
        tris = sum(len(poly.vertices) - 2 for poly in o.data.polygons)
        report.append((name, len(o.data.polygons), tris))

    for name, polys, tris in report:
        print(f"  {name:<12} 面 {polys:>5}  三角 {tris:>5}")

    bpy.ops.export_scene.gltf(
        filepath=OUT,
        export_format="GLB",
        export_apply=True,
        export_yup=True,
        use_selection=False,
    )
    size = os.path.getsize(OUT)
    print(f"EXPORTED {OUT}  {size/1024:.1f} KB")
    # 顶层对象清单，前端按名字取件，名字变了必须在两边同时改
    print("NODES:", ",".join(sorted(o.name for o in bpy.context.scene.objects)))


main()
