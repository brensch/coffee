"""Generator for plan_v50.json: v45 (the v49 order layout) plus the v50 always-on parts:
- J7 front panel 6 -> 7-pin (power switch input again), same place;
- R28 (10k pull-up) and R29 (1k series) for the power switch, in the switch-resistor row with R18-R21;
- the heater-enable relay driver above the heater's: R7 (3.3k gate pull-down), Q4 (AO3400A), and D9
  (coil flyback) at J2, whose pin 3 now carries the relay coil.
Run from hardware/controller: python3 plan_v50_make.py [png]"""
import json, os, subprocess, sys
HC = os.path.dirname(os.path.abspath(__file__))
q = json.load(open(f"{HC}/plan_v45.json"))
p = q["place"]
p["R28"] = [31.3, 68.0, 90, "F"]
p["R29"] = [32.9, 68.0, 90, "F"]
p["R7"] = [51.2, 64.2, 270, "F"]     # stacked above the heater's R4 / Q1, same orientation
p["Q4"] = [54.6, 64.2, 180, "F"]
p["D9"] = [47.8, 65.4, 0, "F"]       # in the free space left of the drivers, a few mm from J2
p["J10"][0] = round(p["J10"][0] - 0.1, 2)   # the 7-pin J7 is 1.25 mm wider: keep the courtyards apart
q["bottom_text"] = [["coffee v50"] + t[1:] for t in q["bottom_text"]]
json.dump(q, open(f"{HC}/plan_v50.json", "w"), indent=1)
if len(sys.argv) > 1:
    env = dict(os.environ, PLACE_JSON="plan_v50.json", BUILD_DIR=os.environ.get("BUILD_DIR", f"{HC}/build/v50"))
    r = subprocess.run(f"source ~/opt/kienv.sh && python3 check_place.py {sys.argv[1]}", shell=True, cwd=HC, env=env,
                       capture_output=True, text=True, executable="/bin/bash")
    print("\n".join(l for l in (r.stdout + r.stderr).splitlines()
                    if not l.startswith(("Warn", "./pcbnew")) and "swig" not in l and "Debug:" not in l))
