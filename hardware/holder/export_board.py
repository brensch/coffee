#!/usr/bin/env python3
"""Board inputs for holder.py, from a routed board (KiCad pcbnew) and its 3D model (render3d.py's board.glb).

    source ~/opt/kienv.sh && python3 export_board.py VER board.kicad_pcb parts-120v.json [board.glb]

Writes _court_VER.json, _tht_VER.json, _mains_pads_VER.json here; with board.glb also _parts_VER.json
(the part bodies' boxes; needs trimesh, so run that step from ~/opt/holder-venv: --glb-only).
Coordinates: board mm, x right, y down from the top-left corner (holder.py flips y itself).
"""
import json, os, sys

HERE = os.path.dirname(os.path.abspath(__file__))


def board_files(ver, pcb, parts):
    import pcbnew
    b = pcbnew.LoadBoard(pcb)
    # origin: the outline's centreline (the edge bbox includes half the Edge.Cuts line width)
    edges = [d for d in b.GetDrawings() if d.GetLayer() == pcbnew.Edge_Cuts]
    lw = max(d.GetWidth() for d in edges)
    bb = b.GetBoardEdgesBoundingBox()
    ox, oy = bb.GetLeft() + lw // 2, bb.GetTop() + lw // 2
    mm = lambda v, o=0: round(pcbnew.ToMM(v - o), 2)
    mains = set(json.load(open(parts)).get("mains_nets", []))
    court, tht, mpads = {}, [], []
    for fp in b.GetFootprints():
        r = fp.GetReference()
        fp.BuildCourtyardCaches()
        # front courtyards only: the cover's side. A back-side part (TP1, a bare pad) has none: zeros.
        poly = fp.GetCourtyard(pcbnew.F_CrtYd)
        pts = [poly.CVertex(i) for i in range(poly.TotalVertices())]      # the polygon itself, not its stroke
        court[r] = ([mm(min(v.x for v in pts), ox), mm(min(v.y for v in pts), oy),
                     mm(max(v.x for v in pts), ox), mm(max(v.y for v in pts), oy)] if pts else [0.0] * 4)
        for p in fp.Pads():
            q = p.GetPosition()
            if p.GetAttribute() == pcbnew.PAD_ATTRIB_PTH:
                s = p.GetSize(pcbnew.F_Cu) if pcbnew.Version()[0] >= "9" else p.GetSize()
                tht.append([r, mm(q.x, ox), mm(q.y, oy), round(pcbnew.ToMM(max(s.x, s.y)), 2)])
            if p.GetNetname() in mains:
                pb = p.GetBoundingBox()
                mpads.append([r, p.GetNumber(), p.GetNetname(), mm(pb.GetLeft(), ox), mm(pb.GetTop(), oy),
                              mm(pb.GetRight(), ox), mm(pb.GetBottom(), oy)])
    for name, data in (("court", court), ("tht", tht), ("mains_pads", mpads)):
        json.dump(data, open(os.path.join(HERE, f"_{name}_{ver}.json"), "w"))
    print(f"_court/_tht/_mains_pads_{ver}.json: {len(court)} courtyards, {len(tht)} pin tails, {len(mpads)} mains pads")


def part_boxes(ver, glb):
    """Every solid in render3d.py's board.glb as an axis-aligned box: [x0, y0, z0, x1, y1, z1, name], z up
    from the board's back face (the GLB is y-up-the-board, so y flips). The board body itself is left out."""
    import trimesh
    sc = trimesh.load(glb)
    out = []
    for node in sc.graph.nodes_geometry:
        T, g = sc.graph[node]
        m = sc.geometry[g].copy()
        m.apply_transform(T)
        (x0, y0, z0), (x1, y1, z1) = m.bounds
        if z0 < 0.01 and z1 - z0 < 1.7 and x1 - x0 > 60:     # the board body (1.6 mm, full width)
            continue
        if min(x1 - x0, y1 - y0, z1 - z0) < 0.02:              # flat decals (pin-1 dots, markings) on a body
            continue
        if z1 <= 1.605:                                         # nothing above the board's top face (holder.py
            continue                                            # only looks above it; pin tails come from _tht)
        out.append([round(x0, 2), round(-y1, 2), round(z0, 2), round(x1, 2), round(-y0, 2), round(z1, 2), node])
    json.dump(out, open(os.path.join(HERE, f"_parts_{ver}.json"), "w"))
    print(f"_parts_{ver}.json: {len(out)} bodies")


if __name__ == "__main__":
    if sys.argv[1] == "--glb-only":
        part_boxes(sys.argv[2], sys.argv[3])
    else:
        ver, pcb, parts = sys.argv[1:4]
        board_files(ver, pcb, parts)
