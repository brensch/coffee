# Controller board

Schematic as code (SKiDL). The design, the calculations and the layout rules are in
[docs/CIRCUIT.md](../../docs/CIRCUIT.md).

```sh
python3 -m venv .venv && .venv/bin/pip install -r requirements.txt
.venv/bin/python controller.py                 # 230 V: ERC + design checks -> build/
MAINS_V=120 .venv/bin/python controller.py     # 120 V variant
```

Layout (KiCad 9 + Freerouting; see docs/CIRCUIT.md "Layout"):

```sh
python3 -m venv --system-site-packages .venv && .venv/bin/pip install -r requirements.txt
.venv/bin/python layout.py      # place, route, pour, DRC (must be clean), fab outputs -> build/fab/
```

Footprints not in KiCad's library (`coffee.pretty/`: ESP32-C6-WROOM-1/1U, H11AA1 lead-bend) are
drawn from the land patterns in their datasheets (hardware/datasheets/SOURCES.md).

`build/` holds the generated KiCad netlist (import it into KiCad's PCB editor: File → Import → Netlist)
and the BOM CSVs. Generation fails if the ERC, the isolation check, the firmware pin-map
check or the boot-safe SSR check fails.
