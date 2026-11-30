# Datasheets and sources

The design was checked against these documents. The PDFs themselves are not
committed (manufacturers' copyright; `.gitignore`): re-download them from the
links. Where a manufacturer site blocked downloads, the link is a distributor's
copy of the manufacturer's own PDF.

| Part / document | Used for | Source |
|---|---|---|
| ESP32-C6-WROOM-1/1U datasheet v1.4 | pin map (Table 3-1), straps (§4), land pattern (fig. 11-1/11-2), ordering codes | https://www.espressif.com/sites/default/files/documentation/esp32-c6-wroom-1_datasheet_en.pdf |
| ESP32-C6 datasheet v1.6 | reset pull states (Table 2-1), weak pull 45 kΩ (Table 5-4), USB full speed | https://www.espressif.com/sites/default/files/documentation/esp32-c6_datasheet_en.pdf |
| ESP32-C6 hardware design guidelines, PCB layout | module/antenna placement, 15 mm clearance | https://docs.espressif.com/projects/esp-hardware-design-guidelines/en/latest/esp32c6/pcb-layout-design.html |
| MAX31855 | pinout, supply 3.0–3.6 V, T− not to GND, 10 nF differential cap | https://www.analog.com/media/en/technical-documentation/data-sheets/MAX31855.pdf |
| ADS1115 (TI SBAS444E) | pinout, input range vs VDD, address | https://www.ti.com/lit/ds/symlink/ads1115.pdf |
| AO3400A (AOS) | VGS(th) 0.65–1.45 V, RDS(on) | https://aosmd.com/res/datasheets/AO3400A.pdf |
| AP2112 (Diodes) | SOT25 pinout, 600 mA, dropout, ceramic-stable, θJA | https://www.diodes.com/assets/Datasheets/AP2112.pdf |
| AMS1117 | dropout, output-capacitor requirement (why it was replaced) | http://www.advanced-monolithic.com/pdf/ds1117.pdf |
| USBLC6-2 (ST DS4260) | SOT23-6L pinout | https://www.st.com/resource/en/datasheet/usblc6-2.pdf |
| PESD5V0S1BA (Nexperia) | bidirectional, SOD323, 5 V | https://assets.nexperia.com/documents/data-sheet/PESD5V0S1BA.pdf |
| H11AA1M (onsemi) | package options, land pattern, isolation, creepage, CTR | https://www.mouser.com/datasheet/2/149/H11AA1M-278418.pdf |
| LTV-814 (Lite-On) | confirms it's a 4-pin part (not a substitute) | https://optoelectronics.liteon.com/upload/download/DS70-2015-0025/LTV-814%20series%20Aug25%20revE.PDF |
| Littelfuse 372 (TR5) | F1: 100 mA T 250 V, 5.08 mm pitch, part numbering | https://www.mouser.com/datasheet/2/240/Littelfuse_Fuse_372_Datasheet_pdf-357504.pdf |
| Vishay CRCW (e3) | 2512 1 W, 500 V operating | https://www.vishay.com/docs/20035/dcrcwe3.pdf |
| KOA HV73 | 2512 high-voltage option | https://www.koaspeer.com/pdfs/HV73.pdf |
| GCT USB4105 | USB-C receptacle | https://gct.co/files/drawings/usb4105.pdf |
| ADuM3160 | USB isolator: full/low speed, 2.5 kV rms, UL 1577 | https://www.analog.com/media/en/technical-documentation/data-sheets/ADuM3160.pdf |
| Crydom Series 1 (D2425) | heater SSR: 3–32 VDC in, zero-cross, 25 A, 1.15 V drop, KS101 cover | https://www.farnell.com/datasheets/2362870.pdf |
| Omron G3NA | alternative heater SSR (5–24 VDC in) | https://files.omron.eu/downloads/latest/datasheet/en/j166_g3na_solid_state_relays_datasheet_en.pdf |
| Omron G3MB | pump/valve SSR: DC5 input, zero-cross, built-in snubber, 2 A | https://people.ece.cornell.edu/land/courses/ece4760/FinalProjects/s2004/daw33/RemoteOutlet/datasheets/D20G3MB0503.pdf |
| TE T9A | heater-enable relay T9AS1D22-5 (QC contacts, 5 V 200 mA coil, UL E58304) | https://datasheet.chipsmall.com/T9AS5D12-12/238647.pdf |
| Mean Well IRM-05 | 5 V 1 A, UL/IEC 62368-1, < 0.1 W no load | https://www.meanwell.com/Upload/PDF/IRM-05/IRM-05-SPEC.PDF |
| MOV 10D series | 10D271K = 175 VAC, 10D561K = 350 VAC | https://semiware.com/uploads/datasheet/MOV-10D.pdf |
| Gaggia Classic 2019 120 V wiring schematic | stock wiring, 184 °C thermal fuse, no mains fuse | https://www.wholelattelove.com/cdn/shop/files/GAGGIA_CLASSIC_2019_Wiring_Schematic.pdf |
| Gaggia Classic Evo/E24 parts diagram (Exp.EG1003 Rev.01) | E24 parts: 120 V harness, thermostats 107/145 °C, pump, no cup heater listed | https://cdn.shopify.com/s/files/1/0076/7649/3888/files/Diagram_SEV_EG1003_GAGGIA_CLASSIC_EVO-E24_Rev01_12NC_20230706.pdf |
| Gaggia Classic service manual rev04 | auto-off only on 230/240 V STAND-BY versions | https://cdn.shopify.com/s/files/1/0076/7649/3888/files/SMA_GAGGIA_CLASSIC_REV04_EN.pdf |
| Gaggia Classic Pro E24 US manual | user instructions | https://cdn.shopify.com/s/files/1/0076/7649/3888/files/6420-010-18419-MANUAL-GAG.-CLASSIC-E24-USA-Rev-00.pdf |
| Gaggia NA product page | US E24: 1370 W boiler, 9 bar OPV, stainless-steel finish | https://gaggia-na.com/products/gaggia-classic-pro |
