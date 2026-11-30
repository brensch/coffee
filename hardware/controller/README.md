# Controller board v2

One board that drives a Gaggia Classic Pro: an ESP32-S3, the 5 V supply, zero-cross sensing,
three zero-cross triacs (heater, pump, valve), and the thermocouple and pressure inputs. The mains
side and the SELV side are split by a 7 mm copper-free band with milled slots. The design and its
calculations are in [docs/CIRCUIT.md](../../docs/CIRCUIT.md), and the install plan is in
[docs/INSTALL.md](../../docs/INSTALL.md).

## Look at it
- `build/coffee-controller-120v.kicad_pcb`: open it in KiCad 7 or later.
- `build/coffee-controller-120v.png` / `.pdf` / `-top.svg` / `-bottom.svg`: quick views.
- `build/coffee-controller-120v-drc.rpt`: DRC report. 0 errors; the warnings left are
  silkscreen overlaps, two thermal-spoke counts and one dangling stub.
- `build/coffee-controller-120v-fab/`: gerbers, drill file and pick-and-place CSV.
- `build/bom-120v.csv`: the BOM.

## Rebuild
```sh
python3 -m venv .venv && .venv/bin/pip install -r requirements.txt
.venv/bin/python controller.py            # schematic: ERC + design checks -> netlist, BOM, parts.json
source ~/opt/kienv.sh && python3 layout.py # placement only; routing: ext_route.py fastroute (below)
MAINS_V=120 .venv/bin/python controller.py && python3 layout.py --mains 120
```

Layout environment (`~/opt/kienv.sh`): KiCad's pcbnew Python (7, or 8+ as on schlinux's KiCad 9) and its
footprints (`KICAD7_FOOTPRINT_DIR`), and **fastroute 0.1.14** (`FASTROUTE`), the Rust Specctra router every board
since v31 was routed with: `git clone --branch v0.1.14 https://github.com/parisxmas/fastroute ~/opt/fastroute &&
cargo build --release` there. 3D/holder: `~/opt/kicad3d` (KiCad's 3dmodels plus Espressif's ESP32-C6-MINI-1U.STEP),
`~/opt/cad-venv` (cascadio, trimesh, scipy), `~/opt/holder-venv` (build123d, trimesh, rtree, networkx).

`layout.py` needs:
- **KiCad 7's pcbnew Python and footprint libraries.** No root access? Extract the Ubuntu debs:
  `apt-get download kicad kicad-footprints …`, then `dpkg -x` each one, then source an env file
  that sets `PYTHONPATH`, `LD_LIBRARY_PATH` and `KICAD7_FOOTPRINT_DIR`.
- **Freerouting 2.1.0** (`fr-2.1.0.jar`, Java 21). Don't use the 2.5.0 native CLI: it hangs at
  0% CPU after an internal crash.

**Status:** generated, routed and DRC-checked by code. Not yet reviewed by a person, and not yet
built. Review the mains side before ordering.
