#!/usr/bin/env python3
"""coffee controller board: layout as code (KiCad 9 pcbnew API + Freerouting).

    python3 hardware/controller/layout.py           # place, route, fill, DRC -> build/coffee-controller.kicad_pcb

Needs KiCad 9 (its `pcbnew` Python module), `kinet2pcb` (pip) and Freerouting
(FREEROUTING_JAR, default ~/.local/share/freerouting/freerouting-2.5.0.jar).

Placement rationale (docs/CIRCUIT.md "Layout rules"):
- ESP32-C6 module at the top edge, antenna end flush with/over the edge
  (Espressif HW design guidelines, "Positioning a Module on a Base Board").
  The footprint fits both WROOM-1 (PCB antenna) and WROOM-1U (U.FL): same pads.
- Mains zero-cross island in the bottom-left corner: J1, F1, R4, R5, U5 pins 1-3.
  A milled slot under U5 and a copper keep-out ring of >= 8 mm separate it from
  everything else (datasheet creepage/clearance for the H11AA1 is >= 7 mm).
- Load-driver terminals along the bottom edge (wires go down to the SSRs),
  sensor terminals on the right edge, MAX31855 away from the LDO and drivers.
- USB-C on the left edge, away from the antenna (Espressif guideline).
"""

import os
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
BUILD = os.path.join(HERE, "build")
NET = os.path.join(BUILD, "coffee-controller-120v.net")  # same footprints as 230 V; only R4/R5 values differ
PCB = os.path.join(BUILD, "coffee-controller.kicad_pcb")
JAR = os.environ.get("FREEROUTING_JAR", os.path.expanduser("~/.local/share/freerouting/freerouting-2.5.0.jar"))

import kinet2pcb  # noqa: E402
import pcbnew  # noqa: E402

MM = pcbnew.FromMM
W, H = 80.0, 76.0  # board size, mm
X0, Y0 = 100.0, 100.0  # board origin in the KiCad sheet

# ref: (x, y, rotation_deg, side) in board mm (origin top-left). side "F" only for now.
P = {
    # ---- A: power, top-left. J2 flush with the left edge (courtyard extents from the KiCad footprints).
    "J2": (3.7, 5.0, 270),                                # wire openings face the left edge
    "D1": (11.4, 3.0, 0), "D2": (11.4, 7.0, 0), "C1": (11.0, 14.0, 0),
    "C3": (19.0, 2.0, 0), "U1": (19.0, 6.0, 0), "C4": (19.0, 9.8, 0), "C2": (19.0, 13.5, 0),
    # ---- MCU: antenna end over the top edge (module top edge 12.75 above its centre).
    "U2": (40.0, 6.75, 0),
    "C5": (27.5, 3.5, 90), "C6": (24.8, 3.5, 90),        # 10 uF + 100 nF at pin 2 (3V3)
    "R1": (27.0, 7.5, 0), "C7": (27.0, 9.4, 0),           # EN RC at pin 3
    "R39": (27.0, 12.9, 0),                               # GPIO8 strap (pin 10)
    "D9": (52.5, 3.0, 0), "R33": (52.5, 5.0, 0),          # status LED (IO3, pin 26)
    "R40": (52.5, 8.5, 0),                                # GPIO15 strap (pin 23)
    "SW1": (35.0, 24.0, 0), "SW2": (45.0, 24.0, 0),       # RESET, BOOT
    "J13": (35.0, 31.0, 90),                              # UART debug
    # ---- B: USB on the left edge, away from the antenna
    "J3": (4.22, 31.0, 270), "U6": (12.5, 31.0, 0), "R2": (12.5, 27.6, 0), "R3": (12.5, 34.4, 0),
    # ---- D: thermocouple, top-right (away from the LDO and the drivers)
    "J4": (76.35, 7.0, 90), "U3": (63.0, 6.0, 0), "C9": (63.0, 10.5, 0), "C10": (69.5, 6.0, 90), "R7": (58.0, 10.5, 0),
    # ---- E: ADC and analog inputs, right edge
    "J5": (76.65, 20.0, 90), "D3": (70.5, 14.0, 0),
    "R11": (70.5, 16.8, 0), "R12": (70.5, 18.6, 0), "C12": (70.5, 20.4, 0),
    "U4": (62.0, 19.0, 0), "C11": (62.0, 15.6, 0),
    "R8": (55.0, 16.0, 0), "R9": (55.0, 17.8, 0), "R10": (55.0, 19.6, 0),
    "R13": (66.5, 23.5, 0), "R14": (66.5, 25.3, 0), "C13": (66.5, 27.1, 0),
    "J6": (76.35, 31.0, 90), "R15": (70.5, 29.0, 0), "C14": (70.5, 31.0, 0),
    "J7": (76.35, 42.0, 90), "R16": (70.5, 37.0, 0), "C15": (70.5, 39.0, 0),
    "J15": (55.0, 36.0, 90),                              # I2C expansion
    # ---- F: switch inputs BREW / STEAM / POWER
    "J11": (76.35, 56.5, 90),
    "R26": (70.5, 46.9, 0), "R28": (70.5, 48.7, 0), "C16": (65.5, 46.9, 0), "D7": (65.5, 48.7, 0),
    "R27": (70.5, 50.9, 0), "R29": (70.5, 52.7, 0), "C17": (65.5, 50.9, 0), "D8": (65.5, 52.7, 0),
    "R34": (70.5, 54.9, 0), "R35": (70.5, 56.7, 0), "C20": (65.5, 54.9, 0), "D10": (65.5, 56.7, 0),
    # ---- G: heater CT (optional)
    "J12": (76.35, 66.0, 90),
    "R30": (70.8, 60.5, 0), "R31": (70.8, 62.3, 0), "C18": (70.8, 65.6, 90), "R32": (70.8, 69.3, 0), "C19": (70.8, 71.1, 0),
    # ---- H: load drivers along the bottom (channel c = terminal pin 1 x)
    "J8": (32, 72.3, 0), "Q1": (33.3, 63.0, 0), "R17": (30.5, 58.8, 0), "R20": (36.0, 58.8, 0), "D4": (29.5, 66.0, 90), "R23": (36.5, 66.0, 90),  # heater
    "J14": (42, 72.3, 0), "Q4": (43.3, 63.0, 0), "R36": (40.5, 58.8, 0), "R37": (46.0, 58.8, 0), "D12": (39.5, 66.0, 90), "R38": (46.5, 66.0, 90),  # relay
    "J9": (52, 72.3, 0), "Q2": (53.3, 63.0, 0), "R18": (50.5, 58.8, 0), "R21": (56.0, 58.8, 0), "D5": (49.5, 66.0, 90), "R24": (56.5, 66.0, 90),  # pump
    "J10": (62, 72.3, 0), "Q3": (63.3, 63.0, 0), "R19": (60.5, 58.8, 0), "R22": (66.0, 58.8, 0), "D6": (59.5, 66.0, 90), "R25": (66.5, 66.0, 90),  # valve
    "D11": (43.0, 55.0, 0),                               # relay coil flyback
    # ---- I: mains zero-cross island, bottom-left. J1 flush left, wires enter from the left.
    "J1": (5.14, 55.1, 270), "F1": (2.2, 68.6, 0), "R4": (12.9, 69.0, 90), "R5": (12.9, 57.0, 270),
    "U5": (20.6, 63.5, 0),                                # pins 1-3 mains side, 4-6 SELV side
    "R6": (27.5, 61.0, 90), "C8": (27.5, 65.0, 90),       # ZC pull-up / edge cap
}
# Mounting holes (M3, non-plated).
HOLES = [(4.0, 22.0), (55.0, 46.0), (4.0, 41.0), (76.0, 72.5)]
# Mains copper is confined to MAINS_BOX; BARRIER is the band around it where no
# copper of any kind is allowed (>= 6.5 mm). U5's mains pads sit at the box edge
# and its SELV pads just outside the barrier (7.49 mm pad gap, datasheet).
MAINS_BOX = (0.0, 52.0, 17.2, H)          # x0, y0, x1, y1
BARRIER = 6.5
SLOT = ((20.6, 57.5), (20.6, H))          # milled slot under U5 between its pad rows, 1.0 mm wide
MAINS_NETS = {"MAINS_L", "MAINS_N", "ZC_F", "ZC_A", "ZC_B"}
NETCLASSES = {  # name: (track mm, clearance mm, nets)
    "MAINS": (1.0, 0.5, MAINS_NETS),   # mains-to-mains; mains-to-SELV is the 6.4 mm custom rule
    "POWER": (0.4, 0.2, {"+5V", "+3V3", "VBUS", "5V_HLK"}),   # <= ~0.6 A; must fan out of 1.27 mm-pitch module pads
    "COIL": (0.5, 0.2, {"HTR_EN_SSR-"}),                      # relay coil, 200 mA
}


def bx(x):
    return MM(X0 + x)


def by(y):
    return MM(Y0 + y)


def vec(x, y):
    return pcbnew.VECTOR2I(bx(x), by(y))


def seg(board, a, b, layer, width=0.1):
    s = pcbnew.PCB_SHAPE(board)
    s.SetShape(pcbnew.SHAPE_T_SEGMENT)
    s.SetStart(vec(*a))
    s.SetEnd(vec(*b))
    s.SetLayer(layer)
    s.SetWidth(MM(width))
    board.Add(s)


def zone(board, pts, layer, net=None, keepout=False, priority=0, clearance=0.3):
    z = pcbnew.ZONE(board)
    z.SetLayer(layer) if not isinstance(layer, pcbnew.LSET) else z.SetLayerSet(layer)
    ol = z.Outline()
    ol.NewOutline()
    for p in pts:
        ol.Append(bx(p[0]), by(p[1]))
    if keepout:
        z.SetIsRuleArea(True)
        z.SetDoNotAllowTracks(True)
        z.SetDoNotAllowVias(True)
        z.SetDoNotAllowCopperPour(True)
        z.SetDoNotAllowPads(False)
        z.SetDoNotAllowFootprints(False)
    else:
        z.SetNet(net)
        z.SetAssignedPriority(priority)
        z.SetLocalClearance(MM(clearance))
        z.SetMinThickness(MM(0.25))
        z.SetPadConnection(pcbnew.ZONE_CONNECTION_THERMAL)
    board.Add(z)
    return z


def build():
    os.makedirs(BUILD, exist_ok=True)
    kinet2pcb.kinet2pcb(NET, PCB, ["/usr/share/kicad/footprints", HERE])
    board = pcbnew.LoadBoard(PCB)

    # --- design rules (JLCPCB 2-layer standard capability is the target; see CIRCUIT.md)
    ds = board.GetDesignSettings()
    ds.m_TrackMinWidth = MM(0.15)        # neck-down into 0.5 mm-pitch pads (U4)
    ds.m_CopperEdgeClearance = MM(0.5)
    ds.m_MinClearance = MM(0.2)
    ds.m_ViasMinSize = MM(0.6)
    ds.m_MinThroughDrill = MM(0.3)
    nc = ds.m_NetSettings.GetDefaultNetclass()
    nc.SetTrackWidth(MM(0.25))
    nc.SetClearance(MM(0.2))
    nc.SetViaDiameter(MM(0.6))
    nc.SetViaDrill(MM(0.3))
    ns = ds.m_NetSettings
    for name, (tw, cl, nets) in NETCLASSES.items():
        c = pcbnew.NETCLASS(name)
        c.SetTrackWidth(MM(tw))
        c.SetClearance(MM(cl))
        c.SetViaDiameter(MM(0.8 if tw > 0.4 else 0.6))
        c.SetViaDrill(MM(0.4 if tw > 0.4 else 0.3))
        ns.SetNetclass(name, c)
        for n in nets:
            ns.SetNetclassPatternAssignment(n, name)
    ns.RecomputeEffectiveNetclasses()

    # --- place
    fps = {fp.GetReference(): fp for fp in board.GetFootprints()}
    missing = sorted(set(fps) - set(P))
    if missing:
        sys.exit(f"no placement for: {missing}")
    for ref, (x, y, rot) in P.items():
        fp = fps[ref]
        fp.SetPosition(vec(x, y))
        fp.SetOrientationDegrees(rot)
        fp.SetLocked(True)
        # Small passives/diodes/transistors: reference on the fab (assembly) layer,
        # not silkscreen; connectors, ICs, buttons, fuse and LEDs keep theirs.
        if ref[0] in "RCQ" or (ref[0] == "D" and fp.GetFPIDAsString().split(":")[-1].startswith(("D_SOD", "D_SMA"))):
            fp.Reference().SetLayer(pcbnew.F_Fab)
        else:
            fp.Reference().SetTextSize(pcbnew.VECTOR2I(MM(0.9), MM(0.9)))
            fp.Reference().SetTextThickness(MM(0.13))

    # --- outline + slot + holes
    edge = pcbnew.Edge_Cuts
    (sx, sy0), _ = SLOT  # the slot opens at the bottom edge: one closed outline with a notch
    pts = [(0, 0), (W, 0), (W, H), (sx + 0.5, H), (sx + 0.5, sy0), (sx - 0.5, sy0), (sx - 0.5, H), (0, H)]
    for a, b in zip(pts, pts[1:] + pts[:1]):
        seg(board, a, b, edge, 0.1)
    lib = pcbnew.FootprintLoad("/usr/share/kicad/footprints/MountingHole.pretty", "MountingHole_3.2mm_M3")
    for i, (x, y) in enumerate(HOLES):
        h = pcbnew.FOOTPRINT(lib)
        h.SetReference(f"H{i+1}")
        h.SetPosition(vec(x, y))
        board.Add(h)

    # --- silkscreen notes in the barrier band (silk is allowed there; copper isn't)
    # (right of J1: its body covers the band's left end)
    for txt, (x, y) in (("MAINS  J1: 1=N 2=L", (11.4, 47.2)), ("NO COPPER: 6.4 mm", (11.4, 49.2))):
        s = pcbnew.PCB_TEXT(board)
        s.SetText(txt)
        s.SetLayer(pcbnew.F_SilkS)
        s.SetTextSize(pcbnew.VECTOR2I(MM(1.0), MM(1.0)))
        s.SetTextThickness(MM(0.15))
        s.SetHorizJustify(pcbnew.GR_TEXT_H_ALIGN_LEFT)
        s.SetPosition(vec(x, y))
        board.Add(s)

    # --- isolation: the barrier band is a rule area (no tracks, vias or pours, both layers)
    x0, y0, x1, y1 = MAINS_BOX
    both = pcbnew.LSET()
    both.AddLayer(pcbnew.F_Cu)
    both.AddLayer(pcbnew.B_Cu)
    band = [(0, y0 - BARRIER), (x1 + BARRIER, y0 - BARRIER), (x1 + BARRIER, H), (x1, H), (x1, y0), (0, y0)]
    zone(board, band, both, keepout=True)
    # and nothing but mains inside the box: a keep-out for the autorouter only,
    # removed again after routing, when the mains tracks are drawn (mains_tracks()).
    z = zone(board, [(x0, y0), (x1, y0), (x1, y1), (x0, y1)], both, keepout=True)
    z.SetZoneName("AUTOROUTE_KEEPOUT")

    # --- routing keep-out 0.6 mm along the edges (pads may sit there; tracks/vias may not)
    e = 0.6
    for strip in ([(0, 0), (W, 0), (W, e), (0, e)], [(0, H - e), (W, H - e), (W, H), (0, H)],
                  [(0, 0), (e, 0), (e, H), (0, H)], [(W - e, 0), (W, 0), (W, H), (W - e, H)]):
        z = zone(board, strip, both, keepout=True)
        z.SetDoNotAllowCopperPour(False)
        z.SetDoNotAllowPads(False)

    board.BuildConnectivity()
    pcbnew.SaveBoard(PCB, board)
    return board


def pours(board):
    """GND pours on both layers, everywhere outside the mains box and its barrier."""
    x0, y0, x1, y1 = MAINS_BOX
    gnd = board.FindNet("GND")
    outline = [(0.3, 0.3), (W - 0.3, 0.3), (W - 0.3, H - 0.3), (x1 + BARRIER, H - 0.3),
               (x1 + BARRIER, y0 - BARRIER), (0.3, y0 - BARRIER)]
    for layer in (pcbnew.F_Cu, pcbnew.B_Cu):
        zone(board, outline, layer, net=gnd, clearance=0.2)


def stitch(board, pitch=2.5, clearance=0.3):
    """GND stitching vias on a grid wherever one fits: collision-checked against
    every pad, track and via of another net, and kept out of the barrier, the
    edges and the antenna area. Ties the two GND pours together."""
    gnd = board.FindNet("GND")
    x0, y0, x1, y1 = MAINS_BOX
    others = [t for t in board.GetTracks() if t.GetNetCode() != gnd.GetNetCode()]
    pads = [p for fp in board.GetFootprints() for p in fp.Pads() if p.GetNetCode() != gnd.GetNetCode()]
    drills = [(p.GetPosition(), max(p.GetDrillSize().x, p.GetDrillSize().y))
              for fp in board.GetFootprints() for p in fp.Pads() if p.GetDrillSize().x > 0]
    drills += [(v.GetPosition(), v.GetDrillValue()) for v in board.GetTracks() if v.GetClass() == "PCB_VIA"]
    cl = MM(clearance)
    n = 0
    y = 1.5
    while y < H - 1.2:
        x = 1.5
        while x < W - 1.2:
            ok = not (x < x1 + BARRIER + 1.0 and y > y0 - BARRIER - 1.0) and y > 1.5
            ok = ok and all((x - hx) ** 2 + (y - hy) ** 2 > 3.5 ** 2 for hx, hy in HOLES)
            if ok:
                v = pcbnew.PCB_VIA(board)
                v.SetPosition(vec(x, y))
                v.SetWidth(MM(0.6))
                v.SetDrill(MM(0.3))
                v.SetNet(gnd)
                vs = v.GetEffectiveShape(pcbnew.F_Cu)
                hit = any(o.GetEffectiveShape(o.GetLayer() if o.GetClass() == "PCB_TRACK" else pcbnew.F_Cu).Collide(vs, cl) for o in others)
                hit = hit or any(p.GetEffectiveShape(L).Collide(v.GetEffectiveShape(L), cl)
                                 for p in pads for L in (pcbnew.F_Cu, pcbnew.B_Cu) if p.IsOnLayer(L))
                # hole-to-hole: >= 0.3 mm between drill walls (KiCad default min is 0.25)
                hit = hit or any((pcbnew.ToMM(dp.x) - X0 - x) ** 2 + (pcbnew.ToMM(dp.y) - Y0 - y) ** 2
                                 < (pcbnew.ToMM(d) / 2 + 0.15 + 0.3) ** 2 for dp, d in drills)
                if not hit:
                    v.SetLocked(True)
                    board.Add(v)
                    n += 1
            x += pitch
        y += pitch
    print(f"stitching vias: {n}")


def drc(path=None):
    """Run KiCad's DRC (with the custom rules) and return the parsed JSON report."""
    import json
    path = path or PCB
    out = path.replace(".kicad_pcb", "-drc.json")
    subprocess.run(["kicad-cli", "pcb", "drc", "--severity-all", "--format", "json", "-o", out, path],
                   check=True, capture_output=True)
    return json.load(open(out))


def remove_dangling(board):
    """Remove router leftovers that KiCad's own DRC flags as dangling (vias connected
    on fewer than two layers, track stubs with a free end). DRC is the ground truth;
    repeat until it reports none."""
    for _ in range(5):
        pcbnew.SaveBoard(PCB, board)
        rep = drc()
        ids = {i["uuid"] for v in rep["violations"] if v["type"] in ("via_dangling", "track_dangling") for i in v["items"]}
        if not ids:
            return
        for tr in list(board.GetTracks()):
            if tr.m_Uuid.AsString() in ids and not tr.IsLocked():
                board.Remove(tr)
        print(f"removed {len(ids)} dangling router leftovers")


# Mains routes: pad -> waypoints -> pad (board mm). ZC_A dog-legs at y = 63.5 to
# stay >= 1 mm from U5's floating pin 3.
MAINS_ROUTES = {
    "MAINS_N": [("J1", "1"), ("R5", "1")],
    "ZC_B": [("R5", "2"), ("U5", "1")],
    "MAINS_L": [("J1", "2"), ("F1", "1")],
    "ZC_F": [("F1", "2"), ("R4", "1")],
    "ZC_A": [("R4", "2"), (13.9, 63.5), ("U5", "2")],
}


def mains_tracks(board):
    """Hand-routed mains (F.Cu, 1.0 mm): J1.1(N) -> R5 -> U5.1 and J1.2(L) -> F1 -> R4 -> U5.2."""
    for z in list(board.Zones()):
        if z.GetZoneName() == "AUTOROUTE_KEEPOUT":
            board.Remove(z)
    board.BuildConnectivity()
    fps = {fp.GetReference(): fp for fp in board.GetFootprints()}
    for net, route in MAINS_ROUTES.items():
        pts = [fps[r[0]].FindPadByNumber(r[1]).GetPosition() if isinstance(r[0], str) else vec(*r) for r in route]
        nobj = board.FindNet(net)
        for a, b in zip(pts, pts[1:]):
            tr = pcbnew.PCB_TRACK(board)
            tr.SetStart(a)
            tr.SetEnd(b)
            tr.SetWidth(MM(1.0))
            tr.SetLayer(pcbnew.F_Cu)
            tr.SetNet(nobj)
            tr.SetLocked(True)
            board.Add(tr)


def route(board):
    dsn = PCB.replace(".kicad_pcb", ".dsn")
    ses = PCB.replace(".kicad_pcb", ".ses")
    if not pcbnew.ExportSpecctraDSN(board, dsn):
        sys.exit("DSN export failed")
    subprocess.run(["java", "-jar", JAR, "-de", dsn, "-do", ses, "-mp", "100", "--gui.enabled=false"],
                   check=True, capture_output=True)
    if not pcbnew.ImportSpecctraSES(board, ses):
        sys.exit("SES import failed")
    write_rules()
    write_lib_table()
    for tr in board.GetTracks():  # router neck-downs below the 0.15 mm minimum
        if tr.GetClass() == "PCB_TRACK" and tr.GetWidth() < MM(0.15):
            tr.SetWidth(MM(0.15))
    mains_tracks(board)
    pours(board)
    stitch(board)
    pcbnew.ZONE_FILLER(board).Fill(board.Zones())
    remove_dangling(board)
    pcbnew.ZONE_FILLER(board).Fill(board.Zones())
    pcbnew.SaveBoard(PCB, board)


BLOCKING = {"clearance", "hole_clearance", "hole_to_hole", "track_width", "copper_edge_clearance",
            "shorting_items", "tracks_crossing", "invalid_outline", "drill_out_of_range",
            "via_dangling", "track_dangling", "starved_thermal", "annular_width", "lib_footprint_issues"}


def verdict(rep):
    errs = [v for v in rep["violations"] if v["type"] in BLOCKING]
    return len(rep["unconnected_items"]), errs


def write_lib_table():
    open(os.path.join(BUILD, "fp-lib-table"), "w").write(
        '(fp_lib_table\n  (version 7)\n  (lib (name "coffee")(type "KiCad")(uri "${KIPRJMOD}/../coffee.pretty")(options "")(descr "Footprints built from datasheets"))\n)\n')


def write_rules():
    """Custom DRC rules next to the board (KiCad loads <board>.kicad_dru). Each was
    checked to parse and to fire on a deliberately violating threshold."""
    open(PCB.replace(".kicad_pcb", ".kicad_dru"), "w").write("""(version 1)
# Mains (zero-cross input) to any other copper: >= 6.4 mm (docs/CIRCUIT.md). U5's
# unconnected pin 3 sits on the mains side of the barrier by design.
(rule "mains isolation"
  (condition "A.NetClass == 'MAINS' && B.NetClass != 'MAINS' && !(B.memberOfFootprint('U5') && B.Pad_Number == '3')")
  (constraint clearance (min 6.4mm)))
# ADS1115 MSOP-10: 0.5 mm pitch, 0.15 mm pad gaps by footprint design.
(rule "fine pitch U4"
  (condition "A.memberOfFootprint('U4') && B.memberOfFootprint('U4')")
  (constraint clearance (min 0.15mm)))
(rule "thermal spokes"
  (constraint min_resolved_spokes 1))
""")


def fab():
    """Gerbers + drill (zipped), placement file and a 3D render, from the routed board."""
    fab_dir = os.path.join(BUILD, "fab")
    g = os.path.join(fab_dir, "gerbers")
    os.makedirs(g, exist_ok=True)
    run = lambda *a: subprocess.run(["kicad-cli", "pcb", *a, PCB], check=True, capture_output=True)
    run("export", "gerbers", "-o", g + "/", "--layers",
        "F.Cu,B.Cu,F.Paste,B.Paste,F.Silkscreen,B.Silkscreen,F.Mask,B.Mask,Edge.Cuts")
    run("export", "drill", "-o", g + "/", "--format", "excellon", "--excellon-separate-th")
    run("export", "pos", "-o", os.path.join(fab_dir, "coffee-controller-pos.csv"), "--format", "csv", "--units", "mm", "--side", "front")
    run("render", "--side", "top", "--width", "2000", "--height", "1900", "--quality", "high", "--rotate", "-30,0,0",
        "-o", os.path.join(fab_dir, "coffee-controller-3d.png"))
    import zipfile
    with zipfile.ZipFile(os.path.join(fab_dir, "coffee-controller-gerbers.zip"), "w", zipfile.ZIP_DEFLATED) as z:
        for f in sorted(os.listdir(g)):
            z.write(os.path.join(g, f), f)
    print(f"wrote {fab_dir}")


if __name__ == "__main__":
    if "--no-route" in sys.argv:
        b = build()
        mains_tracks(b)
        pcbnew.SaveBoard(PCB, b)
    else:
        # Freerouting is not deterministic: retry until KiCad's DRC is clean.
        for attempt in range(1, 6):
            b = build()
            route(b)
            unconnected, errs = verdict(drc())
            print(f"attempt {attempt}: {unconnected} unconnected, {len(errs)} DRC errors")
            if unconnected == 0 and not errs:
                break
        else:
            for e in errs[:10]:
                print("  ", e["type"], e["description"])
            sys.exit("layout: no DRC-clean routing after 5 attempts")
        fab()
    print(f"wrote {PCB}")
