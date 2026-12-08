# Generates schematic.html and schematic.png next to this script: python3 schema/gen.py
# The PNG is rendered in dark mode with a headless Chromium (chromium or google-chrome on PATH).
import html, math, shutil, subprocess
from pathlib import Path

HERE = Path(__file__).resolve().parent
W, H = 1400, 1090
S = []
a = S.append

RES = {
    '47': ('#e8bf1c', '#7b3fa0', '#151515', '#c9a227'),
    '100': ('#7a4a1e', '#151515', '#7a4a1e', '#c9a227'),
    '1k': ('#7a4a1e', '#151515', '#151515', '#7a4a1e', '#7a4a1e'),
    '4k7': ('#e8bf1c', '#7b3fa0', '#d32f2f', '#c9a227'),
    '10k': ('#7a4a1e', '#151515', '#f57c00', '#c9a227'),
}
RBODY = {'1k': '#8db7de'}
HOP = 7

def esc(s): return html.escape(s, quote=False)
def txt(x, y, s, cls, anc='start', rot=None):
    t = f' transform="rotate({rot} {x} {y})"' if rot is not None else ''
    a(f'<text x="{x}" y="{y}" class="{cls}" text-anchor="{anc}"{t}>{esc(s)}</text>')
def dot(x, y, cls, r=2.7): a(f'<circle cx="{x}" cy="{y}" r="{r}" class="end {cls}"/>')
def junction(x, y, cls): dot(x, y, cls, 4.2)

def path(d, cls, dash=False):
    da = ' stroke-dasharray="6 4"' if dash else ''
    a(f'<path d="{d}" class="wu"/>'); a(f'<path d="{d}" class="wr {cls}"{da}/>')

def poly(pts, hops=()):
    """Polyline; hops = points (x, y) on a horizontal or vertical segment where the wire jumps over another one."""
    d = f'M{pts[0][0]},{pts[0][1]}'
    for (x0, y0), (x1, y1) in zip(pts, pts[1:]):
        for hx, hy in hops:
            if y0 == y1 == hy and min(x0, x1) < hx < max(x0, x1):
                s = 1 if x1 > x0 else -1
                d += f' L{hx-s*HOP},{hy} A{HOP},{HOP} 0 0 {1 if s > 0 else 0} {hx+s*HOP},{hy}'
            elif x0 == x1 == hx and min(y0, y1) < hy < max(y0, y1):
                s = 1 if y1 > y0 else -1
                d += f' L{hx},{hy-s*HOP} A{HOP},{HOP} 0 0 {0 if s > 0 else 1} {hx},{hy+s*HOP}'
        d += f' L{x1},{y1}'
    return d

def wire(pts, cls, hops=(), start=True, end=True):
    path(poly(pts, hops), cls)
    if start: dot(*pts[0], cls)
    if end: dot(*pts[-1], cls)

def pill(x, y, text, cls, anc='l', w=52):
    x0 = x if anc == 'l' else (x - w if anc == 'r' else x - w / 2)
    a(f'<rect x="{x0}" y="{y-8}" width="{w}" height="16" rx="8" class="tg {cls}"/>')
    txt(x0 + w / 2, y + 4, text, 'tgt', 'middle')

def resistor(x1, y1, x2, y2, val, half=False):
    L = math.hypot(x2 - x1, y2 - y1); ang = math.degrees(math.atan2(y2 - y1, x2 - x1))
    bl = min(L - 8, 32 if half else 26); bw = 10 if half else 8.5
    mx, my = (x1 + x2) / 2, (y1 + y2) / 2
    a(f'<line x1="{x1}" y1="{y1}" x2="{x2}" y2="{y2}" class="lead"/>')
    a(f'<g transform="translate({mx},{my}) rotate({ang})"><rect x="{-bl/2}" y="{-bw/2}" width="{bl}" height="{bw}" rx="{bw/2}" fill="{RBODY.get(val, "#d9c39c")}" class="rbody"/>')
    b = RES[val]; n = len(b); step = bl * 0.62 / (n - 1)
    for k, col in enumerate(b):
        bx = -bl * 0.31 + k * step + (bl * 0.08 if k == n - 1 else 0)
        a(f'<rect x="{bx-1.4}" y="{-bw/2}" width="2.8" height="{bw}" fill="{col}"/>')
    a('</g>')

def red_led(x1, x2, y):
    """3 mm red LED seen from above, between x1 (cathode, flat side) and x2 (anode)."""
    a(f'<line x1="{x1}" y1="{y}" x2="{x2}" y2="{y}" class="lead"/>')
    r = 6.5; f = 0.68 * r; h = math.sqrt(r * r - f * f); cx = (x1 + x2) / 2
    a(f'<path d="M{cx-f},{y-h} A{r},{r} 0 1 1 {cx-f},{y+h} Z" fill="#e53935" class="ledb"/>')

def ir_led(x, y):
    """5 mm IR LED seen from the side, dome to the right; leads at y (anode) and y+18 (cathode)."""
    a(f'<line x1="{x-10}" y1="{y}" x2="{x+2}" y2="{y}" class="lead2"/><line x1="{x-10}" y1="{y+18}" x2="{x+2}" y2="{y+18}" class="lead2"/>')
    a(f'<rect x="{x}" y="{y-5}" width="5" height="28" fill="#8094ad" class="ledb"/>')
    a(f'<path d="M{x+5},{y-3} L{x+20},{y-3} A12,12 0 0 1 {x+20},{y+21} L{x+5},{y+21} Z" fill="#8094ad" class="ledb"/>')

def ecap_v(x, y0, y1, minus_top):
    a(f'<rect x="{x-12}" y="{y0}" width="24" height="{y1-y0}" rx="4" fill="#24406b" class="ledb"/>')
    sy = y0 if minus_top else y1 - 8
    a(f'<rect x="{x-12}" y="{sy}" width="24" height="8" fill="#c9d6ea"/>')
    txt(x, sy + 7.5, '−', 'minus', 'middle')

def ceramic(x, y):
    a(f'<ellipse cx="{x}" cy="{y}" rx="15" ry="12" fill="#e0a43a" class="ledb"/>')
    a(f'<text x="{x}" y="{y+4}" class="ict" text-anchor="middle" style="fill:#3a2500;font-size:10px">104</text>')

# ================================================================ U1 Olimex, real pinout
BX0, BX1 = 150, 330
def R(i): return 260 + 30 * (i - 1)          # rows 1-10 of the EXT1 / EXT2 headers
E1, E2 = 166, 314                            # pin x
EXT1 = ['+5V', '+3.3V', 'GND', 'ESP_EN', 'GPIO0', 'GPIO1', 'GPIO2', 'GPIO3', 'GPIO4', 'GPIO5']
EXT2 = ['GPI39', 'GPI36', 'GPI35', 'GPI34', 'GPIO33', 'GPIO32', 'GPIO16', 'GPIO15', 'GPIO14', 'GPIO13']
USED = {'+5V', '+3.3V', 'GND', 'GPIO4', 'GPIO5', 'GPIO33', 'GPIO32', 'GPIO16', 'GPIO14', 'GPIO13'}

# ================================================================ layout of the rest
XB, XA = 350, 376                            # lanes of GPIO14 (down) and GPIO13 (up)
XC = 560                                     # GPIO4 climbs back to SIG here
YBOT = 1000                                  # GPIO4 runs below everything
MXL, MXR = 610, 726                          # mux left / right pads
MUXL = [('GND', R(2)), ('VCC', R(3)), ('EN', R(4)), ('S0', R(5)), ('S1', R(6)), ('S2', R(7)), ('S3', R(8)), ('SIG', R(9))]
def CY(k): return 288 + 26 * k
UL, UR = 820, 920                            # ULN left / right pins
U3T, U4T = 217, 567                          # y of pin 1
def Y(k): return 150 + 40 * k if k < 8 else 500 + 40 * (k - 8)   # channel + row; the − row is Y+18
XS, BUS, TX, LX = 1010, 1140, 1250, 1322     # indicator, +5V bus, terminals, IR LED

# ---------------------------------------------------------------- wires (below the parts)
# Olimex power pins
for i, (n, cls) in enumerate((('+5V', 'v5'), ('+3.3V', 'v3'), ('GND', 'gnd')), 1):
    wire([(E1, R(i)), (140, R(i))], cls, end=False); pill(140, R(i), n, cls, 'r')
# GPIO4: goes around below the board and the receivers, then up to the mux SIG
wire([(E1, R(9)), (106, R(9)), (106, YBOT), (XC, YBOT), (XC, R(9)), (MXL, R(9))], 'sig')
junction(XC, 640, 'sig')
# S0-S3
for k in (5, 6, 7): wire([(E2, R(k)), (MXL, R(k))], 'sel')     # GPIO33 -> S0, GPIO32 -> S1, GPIO16 -> S2
wire([(E2, R(10)), (XA, R(10)), (XA, R(8)), (MXL, R(8))], 'sel') # GPIO13 -> S3
# mux EN, VCC, GND
for (m, y), (lab, cls) in zip(MUXL[:3], (('GND', 'gnd'), ('+3.3V', 'v3'), ('GND', 'gnd'))):
    wire([(586, y), (MXL, y)], cls, start=False); pill(586, y, lab, cls, 'r')
# receivers
RY0, RLEG, RGND, RAIL = 760, 846, 872, 905
U5X, U6X = 210, 460
wire([(E1, R(10)), (128, R(10)), (128, RLEG), (U5X - 32, RLEG), (U5X - 32, 816)], 'rx', end=False)               # GPIO5 -> TSOP
wire([(E2, R(9)), (XB, R(9)), (XB, RLEG), (U6X - 32, RLEG), (U6X - 32, 816)], 'rx', hops=[(XB, R(10))], end=False)  # GPIO14 -> TSMP
path(f'M{U5X+32},{RAIL} L{U6X+32},{RAIL}', 'v3')
for cx in (U5X, U6X):
    wire([(cx, 816), (cx, RGND - 8)], 'gnd', start=False, end=False)
    wire([(cx + 32, 816), (cx + 32, RAIL)], 'v3', start=False, end=False); junction(cx + 32, RAIL, 'v3')
junction(390, RLEG, 'rx'); junction(270, RAIL, 'v3'); junction(345, RAIL, 'v3')
# mux C0-C15 -> ULN
for k in range(16):
    ys = CY(k)
    ye = (U3T if k < 8 else U4T) + 26 * (k % 8)
    path(f'M{MXR},{ys} L740,{ys} C770,{ys} 770,{ye} 800,{ye} L{UL},{ye}', 'ch'); dot(MXR, ys, 'ch'); dot(UL, ye, 'ch')
# pin 9 to GND, pin 10 to the +5V bus
p9a, p9b = U3T + 26 * 8, U4T + 26 * 8
wire([(UL, p9a), (810, p9a), (810, p9a + 32), (UL, p9a + 32)], 'gnd', end=False); pill(UL, p9a + 32, 'GND', 'gnd')
wire([(UL, p9b), (812, p9b)], 'gnd', end=False); pill(812, p9b, 'GND', 'gnd', 'r')
for y0, y1 in ((p9a, 474), (p9b, 830)):
    wire([(UR, y0), (926, y0), (926, y1), (BUS, y1)], 'v5', end=False); junction(BUS, y1, 'v5')
path(f'M{BUS},118 L{BUS},850', 'v5')
# outputs
for k in range(16):
    yp = (U3T if k < 8 else U4T) + 26 * (k % 8); y = Y(k); yn = y + 18
    path(f'M{UR},{yp} C950,{yp} 950,{yn} 980,{yn} ' + poly([(980, yn), (TX, yn)], hops=[(BUS, yn)])[len(f'M980,{yn}'):], 'out')
    dot(UR, yp, 'out')
    wire([(XS, yn), (XS, y)], 'out', start=False, end=False); junction(XS, yn, 'out')
    junction(BUS, y, 'v5')
    path(f'M{TX},{y} L{LX-10},{y}', 'v5', dash=True); path(f'M{TX},{yn} L{LX-10},{yn}', 'out', dash=True)

# ---------------------------------------------------------------- parts
# Olimex
txt(BX0, 48, 'U1  Olimex ESP32-POE-ISO (WROOM)', 'ct')
a(f'<rect x="{BX0}" y="60" width="{BX1-BX0}" height="630" rx="5" class="olb"/>')
a('<rect x="176" y="76" width="128" height="134" rx="2" class="olm"/>')
txt(240, 140, 'ESP32-WROOM-32', 'modt', 'middle')
txt(240, 226, 'ESP32-PoE-ISO', 'bt', 'middle')
txt(E1, 244, 'EXT1', 'bt', 'middle'); txt(E2, 244, 'EXT2', 'bt', 'middle')
for x in (E1, E2):
    a(f'<rect x="{x-9}" y="{R(1)-12}" width="18" height="{R(10)-R(1)+24}" rx="2" class="hdr"/>')
for i, (n1, n2) in enumerate(zip(EXT1, EXT2), 1):
    y = R(i)
    for x, n, lx, anc in ((E1, n1, E1 + 14, 'start'), (E2, n2, E2 - 14, 'end')):
        sq = i == 1
        a(f'<rect x="{x-5}" y="{y-5}" width="10" height="10" rx="{0 if sq else 5}" class="opin{"" if n in USED else " off"}"/>')
        txt(lx, y + 4, n, 'ict' if n in USED else 'ictoff', anc)
# what the Olimex board already does with the header pins left free (ESP32-POE-ISO rev N1, WROOM)
for i, note in ((4, 'reset'), (5, 'boot strap'), (6, 'USB console TX'), (7, 'strap, SD DAT0'), (8, 'USB console RX')):
    txt(E1 - 18, R(i) + 4, note, 'pn', 'end')
for i, note in ((1, 'power sense'), (2, 'input only'), (3, 'battery'), (4, 'button BUT1')):
    txt(E2 + 18, R(i) + 4, note, 'pn')
a('<rect x="143" y="586" width="15" height="28" rx="2" class="usb"/>'); txt(166, 604, 'USB', 'bt')
a('<rect x="190" y="620" width="100" height="80" rx="3" class="olr"/>')
txt(240, 652, 'RJ45', 'modt', 'middle'); txt(240, 670, 'Ethernet + PoE', 'mods', 'middle')
# R0
resistor(XC, 640, 500, 640, '10k'); pill(500, 640, 'GND', 'gnd', 'r'); txt(530, 626, 'R0 10 kΩ', 'lbl', 'middle')
# mux
a(f'<rect x="598" y="268" width="140" height="436" rx="4" class="sfe"/>')
txt(668, 486, 'U2  CD74HC4067  16-channel mux', 'ict', 'middle', -90)
for m, y in MUXL:
    a(f'<circle cx="{MXL}" cy="{y}" r="4" class="pad"/>'); txt(MXL + 10, y + 4, m, 'mtx2')
for k in range(16):
    a(f'<circle cx="{MXR}" cy="{CY(k)}" r="4" class="pad"/>'); txt(MXR - 10, CY(k) + 4, f'C{k}', 'mtx2', 'end')
pill(668, 736, '+3.3V', 'v3', 'c'); a('<line x1="668" y1="744" x2="668" y2="792" class="lead"/>'); ceramic(668, 768); pill(668, 800, 'GND', 'gnd', 'c')
txt(646, 766, 'C3 100 nF', 'lbl', 'end'); txt(646, 781, 'next to U2', 'cs', 'end')
# ULN
def uln(ref, top):
    y0, y1 = top - 18, top + 26 * 8 + 18
    for i in range(9):
        y = top + 26 * i
        a(f'<rect x="{UL}" y="{y-3}" width="10" height="6" class="pin"/><rect x="{UR-10}" y="{y-3}" width="10" height="6" class="pin"/>')
    a(f'<rect x="{UL+10}" y="{y0}" width="80" height="{y1-y0}" rx="2" class="ic"/>')
    a(f'<path d="M{UL+38},{y0} A12,12 0 0 0 {UL+62},{y0}" class="notch"/>')
    for i in range(9):
        y = top + 26 * i
        txt(UL + 16, y + 3.5, str(i + 1), 'pnum'); txt(UR - 16, y + 3.5, str(18 - i), 'pnum', 'end')
    txt(UL + 54, (y0 + y1) / 2, f'{ref}  ULN2803A', 'ict', 'middle', -90)
uln('U3', U3T); uln('U4', U4T)
# channels
txt(XS + 50, 118, 'indicator', 'cs', 'middle'); txt(XS + 50, 136, '1 kΩ + red LED', 'cs', 'middle')
txt(1190, 136, '47 Ω ½ W', 'cs', 'middle')
txt(TX, 118, 'terminal', 'cs', 'middle'); txt(1290, 136, 'cable', 'cs', 'middle'); txt(1350, 136, 'IR LED', 'cs', 'middle')
pill(BUS, 110, '+5V', 'v5', 'c')
for k in range(16):
    y = Y(k); yn = y + 18
    red_led(XS, XS + 44, y); resistor(XS + 44, y, BUS, y, '1k')
    resistor(BUS, y, TX, y, '47', True)
    a(f'<rect x="{TX-11}" y="{y-10}" width="22" height="38" rx="2" class="term"/>')
    for yy in (y, yn):
        a(f'<circle cx="{TX}" cy="{yy}" r="6" class="screw"/><line x1="{TX-4}" y1="{yy+4}" x2="{TX+4}" y2="{yy-4}" class="slot"/>')
    ir_led(LX, y)
    txt(LX + 46, y + 13, f'CH{k}', 'chl')
# C2
ecap_v(BUS, 852, 886, False); a(f'<line x1="{BUS}" y1="886" x2="{BUS}" y2="900" class="lead"/>'); pill(BUS, 908, 'GND', 'gnd', 'c')
txt(BUS + 22, 866, 'C2 100 µF', 'lbl'); txt(BUS + 22, 881, 'close to U3 / U4', 'cs')
# receivers
def receiver(cx, ref, name):
    a(f'<rect x="{cx-50}" y="{RY0}" width="100" height="56" rx="4" class="rxb"/>')
    a(f'<ellipse cx="{cx}" cy="{RY0+22}" rx="18" ry="15" class="dome"/>')
    txt(cx, RY0 + 50, f'{ref} {name}', 'mtx', 'middle')
    for k, lx in enumerate((cx - 32, cx, cx + 32)):
        a(f'<rect x="{lx-2}" y="816" width="4" height="6" class="pin"/>'); txt(lx + 5, 834, str(k + 1), 'cs')
    pill(cx, RGND, 'GND', 'gnd', 'c')
receiver(U5X, 'U5', 'TSOP38238'); receiver(U6X, 'U6', 'TSMP98000')
resistor(390, RLEG, 390, RAIL, '4k7'); txt(380, 880, '4.7 kΩ', 'lbl', 'end')
resistor(270, RAIL, 270, 960, '100'); pill(270, 968, '+3.3V', 'v3', 'c'); txt(258, 940, '100 Ω', 'lbl', 'end')
a(f'<line x1="345" y1="{RAIL}" x2="345" y2="972" class="lead"/>'); ecap_v(345, 918, 952, False); pill(345, 972, 'GND', 'gnd', 'c')
txt(363, 934, 'C1 4.7 µF', 'lbl')
txt(BX0, 1028, 'U5, U6: IR receivers, to learn codes from the original remotes', 'cs')
txt(BX0, 1046, 'Ethernet (RMII, LAN8710A) uses GPIO12, 17, 18, 19, 21, 22, 23, 25, 26, 27: none is on EXT1 / EXT2. GPIO15: SD CMD and boot strap.', 'cs')
# legend
LEGEND = [('v5', '+5V'), ('v3', '+3.3V'), ('gnd', 'GND'), ('sig', 'IR pulse, GPIO4 → SIG'), ('sel', 'channel select, S0–S3'),
          ('ch', 'mux outputs, C0–C15'), ('out', 'LED −, ULN outputs'), ('rx', 'receiver outputs')]
lx = BX0
for cls, label in LEGEND:
    a(f'<rect x="{lx}" y="1064" width="26" height="4" rx="2" class="end {cls}"/>')
    txt(lx + 34, 1071, label, 'leg')
    lx += 34 + len(label) * 7.4 + 26

svg = (f'<svg viewBox="0 0 {W} {H}" class="sch" role="img" aria-label="Schematic: an ESP32-POE-ISO drives a CD74HC4067 mux, whose 16 outputs go to two ULN2803A. Each ULN output sinks one IR LED fed from 5 V through 47 Ω, with an optional red indicator LED. Two IR receivers feed GPIO5 and GPIO14.">'
       f'<rect x="0" y="0" width="{W}" height="{H}" rx="8" class="bb"/>' + ''.join(S) + '</svg>')

CSS = r'''
:root{--bg:#f6f8f8;--surface:#fff;--fg:#17242a;--muted:#54666e;--line:#cbd6d9;--sig:#0b6e8f;--v5:#b3261e;--v3:#a85a00;--gnd:#4a5960;--rx:#5b4bb0;--sel:#2e7d32;--ch:#a0307a;--out:#8a5a2b;--on:#fff;
--board:#ecebe5;--wu:rgba(255,255,255,.85);--sans:"IBM Plex Sans",system-ui,sans-serif;--mono:"IBM Plex Mono",ui-monospace,monospace}
@media (prefers-color-scheme:dark){:root{--bg:#10181b;--surface:#172226;--fg:#e2ebee;--muted:#9db0b7;--line:#33454c;--sig:#5cc3e6;--v5:#ff8a80;--v3:#f5b35c;--gnd:#a9bac1;--rx:#b3a6ff;--sel:#81c995;--ch:#f08ad0;--out:#e0b083;--on:#10181b;--board:#2a3337;--wu:rgba(0,0,0,.6);color-scheme:dark}}
*{box-sizing:border-box}
html,body{margin:0;background:var(--board)}
.sch{display:block;width:100%;height:auto;font-family:var(--sans)}
svg text{fill:var(--fg)}
.bb{fill:var(--board)}
.wu{fill:none;stroke:var(--wu);stroke-width:6.5;stroke-linecap:round;stroke-linejoin:round}
.wr{fill:none;stroke-width:3.2;stroke-linecap:round;stroke-linejoin:round}
.wr.v5{stroke:var(--v5)} .wr.v3{stroke:var(--v3)} .wr.gnd{stroke:var(--gnd)} .wr.sig{stroke:var(--sig)} .wr.sel{stroke:var(--sel)} .wr.ch{stroke:var(--ch)} .wr.out{stroke:var(--out)} .wr.rx{stroke:var(--rx)}
.end{stroke:none} .end.v5,.tg.v5{fill:var(--v5)} .end.v3,.tg.v3{fill:var(--v3)} .end.gnd,.tg.gnd{fill:var(--gnd)} .end.sig{fill:var(--sig)} .end.sel{fill:var(--sel)} .end.ch{fill:var(--ch)} .end.out{fill:var(--out)} .end.rx{fill:var(--rx)}
svg .tgt{fill:var(--on);font:600 10.5px var(--mono)}
.lead{stroke:#8d9396;stroke-width:1.8} .lead2{stroke:#8d9396;stroke-width:2.4}
.rbody{stroke:rgba(0,0,0,.35);stroke-width:.8} .ledb{stroke:rgba(0,0,0,.4);stroke-width:.8}
svg .minus{fill:#24406b;font:700 11px var(--mono)}
.ic{fill:#26292b;stroke:#000;stroke-width:.8} .notch{fill:#4a4f52} .pin{fill:#c4c9cc}
svg .ict{fill:#fff;font:600 11px var(--mono)} svg .ictoff{fill:rgba(255,255,255,.5);font:500 10.5px var(--mono)} svg .pnum{fill:#cfd3d5;font:500 9.5px var(--mono)}
.sfe{fill:#c62828;stroke:#7f1414;stroke-width:1} .pad{fill:#e6c15a;stroke:#8a6d18;stroke-width:.8}
svg .mtx{fill:#fff;font:500 10px var(--mono)} svg .mtx2{fill:#fff;font:500 11px var(--mono)}
.rxb{fill:#1f2224;stroke:#000;stroke-width:.8} .dome{fill:#3a3f43;stroke:#000;stroke-width:.8}
.olb{fill:#1f5e3a;stroke:#0f3a22} .olm{fill:#b9bfc2;stroke:#7d868a} .olr{fill:#c9ccce;stroke:#7d868a} .usb{fill:#b9bfc2;stroke:#6b7377}
.hdr{fill:#111;stroke:#000} .opin{fill:#e6c15a;stroke:#8a6d18} .opin.off{fill:#9c8a52;stroke:#5e5021}
svg .modt{fill:#26292b;font:600 10.5px var(--mono)} svg .mods{fill:#3d4346;font:10.5px var(--sans)} svg .bt{fill:rgba(255,255,255,.8);font:500 10.5px var(--sans)}
.term{fill:#2f7d4f;stroke:#1a4a2e} .screw{fill:#c9ccce;stroke:#6b7377} .slot{stroke:#6b7377;stroke-width:1.6}
svg .ct{font:600 13px var(--sans)} svg .cs{font:11.5px var(--sans);fill:var(--muted)}
svg .chl{font:500 10.5px var(--mono);fill:var(--muted)}
svg .pn{font:italic 10.5px var(--sans);fill:var(--muted)}
svg .leg{font:13.5px var(--sans)}
svg .lbl{font:500 12px var(--sans);paint-order:stroke;stroke:var(--board);stroke-width:4px;stroke-linejoin:round}
'''

page = f'''<!doctype html>
<html lang="en">
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>16-channel IR blaster: schematic</title>
<link rel="stylesheet" href="https://fonts.googleapis.com/css2?family=IBM+Plex+Mono:wght@400;500;600&family=IBM+Plex+Sans:wght@400;500;600;700&display=swap">
<style>{CSS}</style>
{svg}
</html>
'''
out = HERE / 'schematic.html'
out.write_text(page, encoding='utf-8')

browser = shutil.which('chromium') or shutil.which('google-chrome') or shutil.which('chromium-browser')
if browser:
    subprocess.run([browser, '--headless', '--disable-gpu', '--hide-scrollbars', '--force-dark-mode',
                    '--blink-settings=preferredColorScheme=0', '--force-device-scale-factor=2',
                    '--virtual-time-budget=10000', f'--window-size={W},{H}',
                    f'--screenshot={HERE / "schematic.png"}', out.as_uri()],
                   check=True, stderr=subprocess.DEVNULL)
else:
    print('Chromium not found: schematic.png not updated')
