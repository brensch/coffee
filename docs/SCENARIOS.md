# Scenarios

Scenario files (`.scn`) script the emulator. Run one with `coffee-emu run file.scn`, or all of them with `coffee-emu test`. You can also paste one into the Lab tab in the UI.

## Language

A scenario is a plain-text script, one statement per line:

```text
name "probe falls off mid-shot"
machine "../models/gaggia_classic_pro_e24_120v.toml"
seed 42
duration 10min
model puck.grind = 1.1                       # override a model parameter
trace boiler.temp, engine.temp, hydraulics.pressure

when engine.state == ready for 10s as warm: brew on
at warm+20s: set probe.fault = detached; mark "probe off"
at warm+40s: brew off
at warm+60s: ramp mains.voltage_v to 200 over 5s

expect always boiler.temp < 175C
expect eventually engine.faults has heater_ineffective from warm+20s by warm+200s
expect at warm+19s: hydraulics.pressure > 7bar
expect never engine.state == fault until warm+19s
```

* Times: `250ms`, `12s`, `5min`, `label`, `label+3s`, `label-1s`.
* Labels are set when a `when ... as label:` rule fires.
* Actions: `brew|steam|water on|off`, `wand open|close`, `fresh puck`,
  `set path = value`, `ramp path to value over dur`, `mark "text"`, `end`.
* Conditions: `signal OP value` with `< <= > >= == != has`, combined with
  `and`, `or`, `not`, parentheses. Words compare against enum signals
  (`engine.state == brewing`, `engine.faults has over_temp`).
* Units on values are checked but not converted (signals use C, bar, g, ml,
  ml/s, V, W, s); `%` and `ms` are scaled.
* Sweeps: `sweep seed 1, 2, 3` and `sweep model heater.cutoff_tolerance_c = -5, 0, 5` run the
  scenario once per value (several sweeps: every combination); reports are tagged `[...]`, traces
  `name.vN.csv`. `coffee-emu test --seeds 1,2,3` (or `run --seeds`) does the seed sweep for every file.
  `test` runs files in parallel (`--jobs N`).
* Timing faults on the lockstep link: `stall engine 300ms`, `stall engine 18 cycles`,
  `restart engine [boot time, default 500ms]`, and `set engine.stall_every = 1s; set engine.stall_len = 100ms`
  (periodic), `set engine.jitter = 0.01; set engine.jitter_max_cycles = 6` (random),
  `set engine.cycle_offset = N` (u32 wrap tests). Contract with the firmware: a late control loop does
  not replay missed cycles; during a stall the physics keeps stepping with the last ActuatorFrame
  latched and the engine gets no frames; its next SensorFrame carries the true, jumped `cycle`
  (wrapping u32) and the true `t_us`. A restart kills the engine process, drops every output for the
  boot time, and starts a fresh engine (its cycle counter and clock from 0) against the hot machine.
  Signals: `engine.stalled`, `engine.missed_cycles`, `engine.stalls`, `engine.restarts`.

### What a pass means

* `always` / `never` / `eventually` must have had their window open **and evaluated at least once**;
  a window after the end of the run, or a label that never fired, fails.
* Any comparison with a NaN operand fails `always`, `never` and `at` (and never satisfies `eventually`),
  even under `not` or `!=`.
* Negative offsets are exact: `expect at done-1s` sees the state one second before `done`, and
  `until done-1s` ends there. The runner keeps a buffer of recent samples for this; looking back more
  than 120 s is rejected when the run starts.
* Assert the physical machine (`puck.flow`, `boiler.water_temp`, `hydraulics.pressure`, `cup.mass`,
  `heater.commanded`, `thermostat.open`) wherever the claim is about the machine; keep `engine.*` for
  the engine's own state and beliefs.

## What you can read and set

```
# Signals (read in conditions, traces, UI)
  time                         s
  boiler.temp                  C
  boiler.water_temp            C
  boiler.water_ml              ml
  portafilter.temp             C
  brew.water_temp              C (last water to reach the puck; held between flows)
  probe.temp                   C
  tc.uv                        uV
  board.temp                   C
  pressure_sensor.mv           mV
  pressure_sensor.pp_mv        mV (peak-to-peak over the cycle)
  hydraulics.pressure          bar
  pump.flow                    ml/s
  opv.flow                     ml/s
  group.flow                   ml/s
  puck.flow                    ml/s
  puck.resistance              bar/(ml/s)
  puck.wet                     0..1
  puck.through_ml              ml
  cup.mass                     g
  tray.ml                      ml
  reservoir.ml                 ml
  steam.flow                   g/s
  steam.total_g                g (vapour out of the wand)
  flash.total_g                g (outflow flashed to vapour at the outlet)
  wand.flow                    ml/s (liquid out of the wand)
  boiler.headspace_ml          ml
  valve.flowing                bool (the valve's real position)
  heater.power                 W
  heater.energy                kJ
  heater.on                    bool
  heater.commanded             bool (what the engine asked for this cycle)
  pump.on                      bool
  valve.open                   bool
  thermostat.open              bool
  fuse.blown                   bool
  mains.voltage                V
  switch.power                 bool
  switch.brew                  bool
  switch.steam                 bool
  switch.water                 bool
  scale.reading                g
  puck.grind                   x normal
  wand.open                    bool
  portafilter.attached         bool
  puck.present                 bool
  engine.state                 enum
  engine.faults                bitmask
  engine.phase                 index
  engine.temp                  C
  engine.setpoint              C
  engine.pressure              bar
  engine.target_pressure       bar
  engine.flow                  ml/s
  engine.target_flow           ml/s
  engine.weight                g
  engine.shot_time             s
  engine.heater_duty           0..1
  engine.pump_duty             0..1
  engine.water                 C
  engine.heat_soak             0..1
  engine.group                 C
  engine.connected             bool
  engine.stalled               bool (the link is withholding frames: a stall or a reboot)
  engine.missed_cycles         count (cycles the engine never saw)
  engine.stalls                count
  engine.restarts              count

# Knobs and faults (`set path = value`)
  switch.power                 on|off
  switch.brew                  on|off
  switch.steam                 on|off
  switch.water                 on|off
  wand.open                    on|off
  portafilter.attached         on|off
  puck.present                 on|off
  puck.auto_fresh              on|off
  puck.fresh                   any (action)
  puck.channel                 R multiplier, 0.5
  reservoir.ml                 ml
  cup.mass                     g
  probe.fault                  ok|open|reversed|short|detached|stuck|adc_dead|cj_dead|partial
  probe.partial_offset         C, reading error of a `partial` probe (default -7)
  probe.partial_tau            s, lag of a `partial` probe (default 30)
  valve.fault                  ok|stuck_closed|stuck_open
  probe.spikes                 prob/conversion, 0.03
  probe.spike_uv               spike size, uV (default 800, ~20 C)
  pressure_sensor.fault        ok|disconnected|stuck
  heater_triac.fault           ok|stuck_on|stuck_off
  pump_triac.fault             ok|stuck_on|stuck_off
  heater.element               ok|open
  pump.fault                   ok|airlock
  fuse.reset                   any (action)
  engine.stall_s               stall the engine this long now (latched actuators)
  engine.stall_cycles          stall the engine this many mains cycles now
  engine.stall_every           s between periodic stalls (0 = off)
  engine.stall_len             s, length of each periodic stall
  engine.jitter                probability per cycle of a random stall
  engine.jitter_max_cycles     longest random stall, cycles (default 6)
  engine.restart               warm-restart the engine process now; value = boot time, s
  engine.cycle_offset          added to the cycle number the engine sees (u32 wrap tests)

```

Every model parameter path (`coffee-emu signals` lists them) can be used with `model path = x` (applied before the run) or `set path = x` (applied mid-run).

## Suite

Marked *(engine)*: written to the agreed behaviour and expected to fail until the engine catches up (see the scenario comments).

- `01_warmup.scn`: cold start reaches ready and holds temperature
- `02_shot_classic.scn`: classic 9 bar shot from a warm machine
- `03_back_to_back.scn`: back-to-back shots 45 s apart hold temperature and yield
- `10_fault_probe_open.scn`: thermocouple wire breaks while ready
- `11_fault_probe_detached.scn`: probe falls out of its hole: heater-ineffective detection *(engine)*
- `12_fault_heater_triac_shorted.scn`: Heater SSR fails shorted: software flags runaway, the steam thermostat holds
- `13_fault_no_water.scn`: empty reservoir: pump runs dry, engine stops the shot
- `14_fault_pressure_sensor.scn`: pressure transducer unplugged mid-shot
- `15_pump_worn.scn`: worn pump (60% stroke volume) runs flat out and still holds ~7.5 bar
- `16_brownout.scn`: mains sags to 102 V (-15%) during warm-up
- `17_grind_too_fine.scn`: grind far too fine: shot chokes and the max time stops it
- `18_channeling.scn`: puck channels mid-shot: flow limit catches it
- `19_probe_emi_spikes.scn`: EMI bursts on the thermocouple reading are rejected
- `20_steam.scn`: steam mode builds saturation pressure, steams, then brew-ready again
- `21_scale_drops_out.scn`: scale disconnects mid-shot: profile max time ends the shot
- `22_blind_basket.scn`: blind basket backflush: profile holds 9 bar, nothing reaches the cup
- `23_tare_holds_after_shot.scn`: cup already holds flush water: shot weight stays tared after the shot
- `24_fault_probe_reversed.scn`: thermocouple plugged in reversed: caught before brew heat
- `25_pressure_self_zero.scn`: transducer zero drift is removed by the power-on self-zero
- `26_fault_probe_stuck_low.scn`: probe reading freezes a few degrees under setpoint: energy-balance heater check
- `27_probe_subthreshold_spikes.scn`: EMI spikes too small to reject must not bias the boiler hot
- `28_fault_probe_short.scn`: thermocouple leads shorted at the plug from power-on: heater-ineffective catches it
- `29_fault_tc_adc_dead.scn`: thermocouple ADC stops answering: heater off within a second or so
- `30_fault_cold_junction_dead.scn`: cold-junction sensor stops answering: no compensation, so no heat
- `31_fault_pump_triac_shorted.scn`: pump triac fails shorted while ready: caught from the pressure, heater off
- `32_fault_pump_triac_shorted_mid_shot.scn`: pump triac fails shorted during a shot: caught when the shot ends
- `33_no_false_pump_stuck.scn`: no stuck-pump false alarm: shots, a blind-basket backflush, steam and a cold start
- `34_selftest_pressure_zero_shifted.scn`: power-on self-test: transducer reads 1.5 bar on a cold, empty boiler
- `36_standby_at_boot.scn`: always-on: mains comes back with every rocker left on, nothing starts
- `37_standby_rocker_and_timeout.scn`: always-on: rocker wakes and sleeps; a forgotten steam switch times out after an hour
- `38_steam_under_load.scn`: steam under a real wand load: the controller must push full heat *(engine)*
- `39_steam_thermostat_tolerance.scn`: steam setpoint against the stock steam thermostat's tolerance (140-150 C) *(engine)*
- `40_stall_mid_shot.scn`: engine loop stalls 300 ms mid-shot: no replay, latched outputs, shot still right
- `41_stall_periodic_heating.scn`: 100 ms engine stalls every second for 2 minutes: temperature control holds
- `42_stall_2s.scn`: engine loop stalls 2 s mid-shot: the engine must notice and say so *(engine)*
- `43_warm_restart_mid_steam.scn`: engine restarts mid-steam with a hot, pressurised boiler: boots to standby, nothing on
- `44_tank_empties_mid_shot.scn`: tank runs dry mid-shot: no-water fault and the pump stops *(engine)*
- `45_tank_empties_mid_backflush.scn`: tank runs dry during a blind-basket backflush *(engine)*
- `46_valve_stuck_closed.scn`: 3-way valve stuck closed: the pump dead-heads, nothing reaches the cup
- `47_valve_stuck_open.scn`: 3-way valve stuck open: no false faults, the boiler stays vented
- `48_heater_ssr_open.scn`: heater SSR fails open while heating: heater-ineffective, no false thermal trips
- `49_heater_element_open.scn`: heater element burns open while ready: heater-ineffective, no false thermal trips
- `50_probe_partial_contact.scn`: probe in poor contact with its seat: reads 7 C low and 30 s late
