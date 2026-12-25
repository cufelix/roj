#!/usr/bin/env python3
"""Writes the scenes, so that the comb and both worlds stay identical across cuts. Run it in film/."""
import json
import random
from pathlib import Path

HONEY, INK = "#FFC629", "#15130F"
W, H, R = 54, 62, 5
URL = "https://raw.githubusercontent.com/cufelix/roj/main/install.sh"
BASE = f"""*{{box-sizing:border-box}}#root{{position:absolute;inset:0;overflow:hidden;font-family:Inter;color:{INK};background:{HONEY}}}
.t{{position:absolute;font-weight:800;letter-spacing:-.03em;line-height:1.02;white-space:nowrap}}
.m{{position:absolute;font-family:'JetBrains Mono';white-space:pre;font-size:32px;line-height:1.5}}
.ink{{position:absolute;inset:0;background:{INK};color:{HONEY}}}
.x{{position:absolute;width:{W}px;height:{H}px;clip-path:polygon(50% 0,100% 25%,100% 75%,50% 100%,0 75%,0 25%);background:{INK}}}
.ink .x{{background:{HONEY}}}.w{{color:#fff}}.d{{opacity:.6}}"""


def comb(cx, cy, r=R):
    pts = [(q, w) for q in range(-r, r + 1) for w in range(-r, r + 1) if abs(q + w) <= r]
    return [(cx + (q + w / 2) * (W + 6) - W / 2, cy + w * (H * 0.75 + 6) - H / 2) for q, w in pts]


def cells(pts):
    return "".join(f'<div class="x i{i}" style="left:{x:.1f}px;top:{y:.1f}px"></div>' for i, (x, y) in enumerate(pts))


LEFT = comb(480, 560)
SCENES = {}

SCENES["here"] = (4.4, "", f"""
<div class="t" id="h1" style="left:90px;top:90px;font-size:98px">The data is here.</div>{cells(LEFT)}
<div class="t" id="h3" style="left:90px;top:930px;font-size:60px">laptop, 20 GB</div>
<div class="ink" id="hp"><div class="t" style="left:1050px;top:90px;font-size:98px">The GPU is there.</div>
<div class="t" style="left:1050px;top:930px;font-size:60px">gpu</div></div>""", """
tl.from(".x",{scale:.55,duration:.6,ease:"back.out(1.6)",stagger:{each:.008,from:"center"}},0);
tl.fromTo("#hp",{clipPath:"inset(0% 0% 0% 100%)"},{clipPath:"inset(0% 0% 0% 50%)",duration:.6,ease:"power3.inOut"},1.9);
tl.to(".x",{scale:0,duration:.3,ease:"power3.in",stagger:{each:.002,from:"edges"}},3.85);
tl.to("#h3",{opacity:0,duration:.25},3.95);""")

SCENES["pair"] = (7.4, """.chip{position:absolute;z-index:9;left:90px;top:640px;width:800px;padding:26px 30px;background:#fff;
color:#15130F;font-family:'JetBrains Mono';font-size:27px;line-height:1.5;white-space:pre}""", f"""
<div class="t" id="p1" style="left:90px;top:90px;font-size:98px">Paste one line.</div>
<div class="m" id="p2" style="left:90px;top:300px">curl -fsSL {URL[:33]}
  {URL[33:]} | sh</div>
<div class="m" id="p3" style="left:90px;top:440px">✓ roj 0.1.0 in ~/.local/bin
✓ laptop is running</div>
<div class="m" id="p4" style="left:90px;top:570px">Now run this on the other machine:</div>
<div class="ink" style="clip-path:inset(0% 0% 0% 50%)">
<div class="t" id="p5" style="left:1050px;top:90px;font-size:98px">Paste one there.</div>
<div class="m" id="p6" style="left:1050px;top:500px">✓ roj 0.1.0 in ~/.local/bin
✓ gpu is running</div>
<div class="m w" id="p7" style="left:1050px;top:630px;font-size:64px;font-weight:700">✓ joined laptop</div>
<div class="t" id="p8" style="left:1050px;top:915px;font-size:60px">No server. No account.</div></div>
<div class="chip" id="chip">curl -fsSL {URL[:33]}
  …/install.sh | sh -s -- roj17b22706565…</div>""", """
tl.from("#p1",{y:60,opacity:0,duration:.5,ease:"expo.out"},0);
tl.from("#p2",{y:30,opacity:0,duration:.4,ease:"expo.out"},.25);
tl.from("#p3",{y:30,opacity:0,duration:.4,ease:"expo.out"},1.2);
tl.from("#p4",{y:30,opacity:0,duration:.4,ease:"expo.out"},1.7);
tl.from("#chip",{scale:.8,opacity:0,duration:.45,ease:"back.out(1.7)"},1.9);
tl.to("#chip",{x:960,y:-350,duration:.7,ease:"power3.inOut"},3);
tl.from("#p5",{y:60,opacity:0,duration:.5,ease:"expo.out"},3.4);
tl.from("#p6",{y:30,opacity:0,duration:.4,ease:"expo.out"},4.2);
tl.from("#p7",{y:30,opacity:0,duration:.4,ease:"expo.out"},4.7);
tl.from("#p8",{y:40,opacity:0,duration:.5,ease:"expo.out"},5.2);""")

SCENES["task"] = (5.2, "", """
<div class="ink" id="k0"></div>
<div class="t" id="k1" style="left:120px;top:110px;font-size:120px">Your agent hands over work.</div>
<div class="m" id="k2" style="left:120px;top:400px;font-size:66px;font-weight:700">roj task gpu</div>
<div class="m" id="k3" style="left:120px;top:510px;font-size:66px;font-weight:700">  "Train on this, send the model back"</div>
<div class="m" id="k4" style="left:120px;top:620px;font-size:66px;font-weight:700">  --data ./dataset</div>
<div class="t" id="k5" style="left:120px;top:880px;font-size:60px">Claude Code, or anything that can run a command.</div>""", """
tl.fromTo("#k0",{clipPath:"inset(0% 0% 0% 50%)"},{clipPath:"inset(0% 0% 0% 100%)",duration:.5,ease:"power3.inOut"},0);
tl.from("#k1",{y:60,opacity:0,duration:.5,ease:"expo.out"},.3);
tl.from("#k2,#k3,#k4",{x:-60,opacity:0,duration:.45,ease:"expo.out",stagger:.25},.6);
tl.from("#k5",{y:40,opacity:0,duration:.5,ease:"expo.out"},1.6);
tl.to("#k1,#k2,#k3,#k5",{opacity:0,duration:.25,ease:"power3.in"},4.8);
tl.to("#k4",{opacity:0,scale:.6,duration:.3,ease:"power3.in"},4.85);""")

random.seed(7)
times = [dict(at=round(0.75 + 3.9 * n / 91 + random.uniform(0, 0.25), 3), up=round(random.uniform(-190, 190))) for n in range(91)]
order = sorted(range(91), key=lambda i: -LEFT[i][0] + random.uniform(-60, 60))
fly = [times[order.index(i)] for i in range(91)]
strip = "".join(f"<div>{n}</div>" for n in range(21))
SCENES["swarm"] = (6.4, """#cnt{position:absolute;left:1050px;top:885px;height:150px;overflow:hidden;display:flex;font-weight:800;
font-size:140px;line-height:150px;letter-spacing:-.03em}#st{width:180px;text-align:right}#st div{height:150px}#cnt span{padding-left:30px}""", f"""
<div class="t" id="s1" style="left:90px;top:90px;font-size:98px">As fast as</div>{cells(LEFT)}
<div class="t" id="s3" style="left:90px;top:930px;font-size:60px">167 s over 1 Gbit</div>
<div class="ink" id="sp"><div class="t" id="s2" style="left:1050px;top:90px;font-size:98px">your network.</div>{cells(LEFT)}
<div id="cnt"><div id="st">{strip}</div><span>GB</span></div></div>""", f"""
const F={json.dumps(fly, separators=(",", ":"))};
tl.fromTo("#sp",{{clipPath:"inset(0% 0% 0% 100%)"}},{{clipPath:"inset(0% 0% 0% 50%)",duration:.5,ease:"power3.inOut"}},0);
tl.from("#s1",{{y:60,opacity:0,duration:.5,ease:"expo.out"}},.1);
tl.from("#s2",{{y:60,opacity:0,duration:.5,ease:"expo.out"}},.5);
tl.from(".x",{{scale:0,duration:.35,ease:"back.out(1.6)"}},.05);
F.forEach((f,i)=>{{tl.to(".i"+i,{{x:960,duration:.95,ease:"power2.inOut"}},f.at);
tl.to(".i"+i,{{y:f.up,duration:.475,ease:"sine.out"}},f.at);tl.to(".i"+i,{{y:0,duration:.475,ease:"sine.in"}},f.at+.475);}});
tl.to("#st",{{y:-3000,duration:4.2,ease:"none"}},1.2);
tl.from("#s3",{{y:40,opacity:0,duration:.5,ease:"expo.out"}},4.9);""")

SCENES["back"] = (3.8, "", """
<div class="ink" id="b0"><div class="t" id="b1" style="left:120px;top:110px;font-size:120px">The model comes back.</div>
<div class="m" id="b2" style="left:120px;top:380px;font-size:56px"><span class="d">laptop $</span> roj recv</div>
<div class="m w" id="b3" style="left:120px;top:500px;font-size:56px;font-weight:700">"from":"main@gpu","kind":"done"
"body":"accuracy 0.96"
"data":[{"name":"model",…}]</div>
<div class="t" id="b4" style="left:120px;top:880px;font-size:60px">Encrypted, verified, resumable.</div></div>""", """
tl.fromTo("#b0",{clipPath:"inset(0% 0% 0% 50%)"},{clipPath:"inset(0% 0% 0% 0%)",duration:.5,ease:"power3.inOut"},0);
tl.from("#b1",{y:60,opacity:0,duration:.5,ease:"expo.out"},.3);
tl.from("#b2",{y:30,opacity:0,duration:.4,ease:"expo.out"},.6);
tl.from("#b3",{y:40,opacity:0,duration:.5,ease:"expo.out"},1.1);
tl.from("#b4",{y:40,opacity:0,duration:.5,ease:"expo.out"},1.7);""")

SCENES["end"] = (4.8, "#lg{position:absolute;inset:0;transform-origin:330px 330px}", f"""
<div class="ink" id="e0"></div><div id="lg">{cells(comb(330, 330, 1))}</div>
<div class="t" id="e1" style="left:580px;top:110px;font-size:380px;line-height:1">roj</div>
<div class="t" id="e2" style="left:120px;top:610px;font-size:92px">Let your agents work across machines.</div>
<div class="m" id="e3" style="left:120px;top:760px;font-size:34px;font-weight:700;background:{INK};color:#fff;padding:22px 30px">curl -fsSL {URL} | sh</div>
<div class="t" id="e4" style="left:120px;top:915px;font-size:56px">github.com/cufelix/roj</div>""", """
tl.fromTo("#e0",{clipPath:"inset(0% 0% 0% 0%)"},{clipPath:"inset(0% 0% 100% 0%)",duration:.5,ease:"power3.inOut"},0);
tl.set("#lg",{scale:1.9},0);
[[0,-700,200],[1,-500,-700],[2,300,-800],[3,0,900],[4,1700,-300],[5,900,900],[6,1600,500]].forEach(([i,x,y])=>
tl.from("#lg .i"+i,{x:x,y:y,duration:.7,ease:"expo.out"},.3+i*.05));
tl.from("#e1",{x:-90,opacity:0,duration:.5,ease:"expo.out"},.9);
tl.from("#e2",{y:50,opacity:0,duration:.5,ease:"expo.out"},1.2);
tl.from("#e3",{y:40,opacity:0,duration:.5,ease:"expo.out"},1.5);
tl.from("#e4",{y:30,opacity:0,duration:.5,ease:"expo.out"},1.8);""")

at, hosts = 0, ""
for name, (dur, css, body, js) in SCENES.items():
    Path(f"compositions/{name}.html").write_text(f"""<template>
<style>{BASE}
{css}</style>
<div id="root" data-composition-id="{name}" data-width="1920" data-height="1080" data-layout-allow-overflow data-layout-allow-overlap>{body}
</div>
<script>
const tl = gsap.timeline({{ paused: true }});{js}
window.__timelines["{name}"] = tl;
</script>
</template>
""")
    hosts += (f'<div id="{name}" data-composition-id="{name}" data-composition-src="compositions/{name}.html" '
              f'data-start="{round(at, 2)}" data-duration="{dur}" data-track-index="1" data-track-kind="graphics" '
              'data-width="1920" data-height="1080"></div>\n')
    at += dur
Path("index.html").write_text(f"""<!doctype html>
<html lang="en"><head><meta charset="UTF-8"/><meta name="viewport" content="width=1920, height=1080"/>
<script src="https://cdn.jsdelivr.net/npm/gsap@3.15.0/dist/gsap.min.js"></script>
<style>*{{margin:0;padding:0;box-sizing:border-box}}html,body{{width:1920px;height:1080px;overflow:hidden;background:{HONEY}}}</style></head>
<body><div id="root" data-composition-id="main" data-start="0" data-duration="{round(at, 2)}" data-width="1920" data-height="1080">
{hosts}</div><script>window.__timelines=window.__timelines||{{}};window.__timelines["main"]=gsap.timeline({{paused:true}});</script></body></html>
""")
hexes = "".join(
    f'<path d="M{x + W / 2:.1f} {y:.1f}l27 15.5v31l-27 15.5l-27 -15.5v-31z"/>' for x, y in comb(100, 100, 1))
Path("../assets/logo.svg").write_text(
    f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 200 200"><rect width="200" height="200" rx="36" fill="{HONEY}"/>'
    f'<g fill="{INK}">{hexes}</g></svg>\n')
