#!/usr/bin/env python3
"""Render the README GIFs as animated illustrations, with numbers from bench/results.
Usage: python make_gifs.py <repo_root> <out_dir>"""
import io, json, sys
from pathlib import Path
from PIL import Image
from playwright.sync_api import sync_playwright

repo, out = Path(sys.argv[1]), Path(sys.argv[2])
res = repo / "bench" / "results"
s = json.loads((res / "live_demo_stream.json").read_text())["sustained10s"]
c = json.loads((res / "connect_bench_loopback.json").read_text())["summaryMs"]
D = dict(fps=round(s["sustainedFps"]), mbps=f'{s["avgBitrateMbps"]:.1f}',
         enc=f'{s["avgHostEncodeMs"]:.1f}', drop=s["droppedFrames"],
         ans=round(c["answer_created_ms"]["median"]), con=round(c["dtls_connected_ms"]["median"]),
         first=round(c["first_frame_shown_ms"]["median"]))

PAGE = r"""<!doctype html><meta charset="utf-8"><style>
*{margin:0;padding:0;box-sizing:border-box}
body{width:860px;height:484px;overflow:hidden;background:#0d1117;color:#e6edf3;font-family:'DM Sans','DejaVu Sans',sans-serif;position:relative}
.a{position:absolute}
.frame{background:#010409;border:2px solid #3d444d;border-radius:14px;padding:8px}
.scr{position:relative;overflow:hidden;border-radius:6px}
.desk{position:absolute;left:0;top:0;width:640px;height:360px;transform-origin:0 0;background:linear-gradient(135deg,#1f4fbf,#6a3fb5 60%,#b0457e)}
.icon{position:absolute;left:34px;width:78px;text-align:center;font-size:15px}
.icon b{display:block;width:52px;height:52px;margin:0 auto 5px;border-radius:12px}
.win{position:absolute;width:390px;height:210px;background:#f6f8fa;color:#1f2328;border-radius:10px;box-shadow:0 18px 40px #0007}
.bar{height:40px;border-bottom:1px solid #d0d7de;padding:9px 14px;font-weight:700;font-size:16px}
.txt{padding:18px;font-size:25px;line-height:1.35}
.task{position:absolute;left:0;right:0;bottom:0;height:34px;background:#0d1117cc}
.task i{position:absolute;top:7px;width:20px;height:20px;border-radius:5px}
.cur{position:absolute;width:0;height:0;border-left:16px solid #fff;border-bottom:11px solid transparent;border-top:11px solid transparent;transform:rotate(45deg);filter:drop-shadow(0 1px 3px #000)}
.touch{position:absolute;width:34px;height:34px;margin:-17px;border-radius:50%;border:3px solid #fff;background:#ffffff55}
.cap{font-size:25px;font-weight:700;text-align:center;width:860px;left:0}
.note{left:0;width:860px;bottom:8px;text-align:center;font-size:12px;color:#8b949e}
.label{font-size:14px;color:#8b949e}
</style><body></body>
<script>
const D=__DATA__;
const clamp=x=>Math.max(0,Math.min(1,x)), ease=x=>{x=clamp(x);return x*x*(3-2*x)};
const seg=(t,a,b)=>ease((t-a)/(b-a)), mix=(a,b,k)=>a+(b-a)*k;
function desk(st,scale){
  const win = st.open>0 ? `<div class="win" style="left:${st.x}px;top:${st.y}px;opacity:${st.open};transform:scale(${mix(.85,1,st.open)})">
    <div class="bar">Notes</div><div class="txt">${st.text}<span style="color:#1f6feb">|</span></div></div>`:'';
  return `<div class="desk" style="transform:scale(${scale})">
    <div class="icon" style="top:30px"><b style="background:#ffd33d"></b>Notes</div>
    <div class="icon" style="top:130px"><b style="background:#3fb950"></b>Files</div>${win}
    <div class="task"><i style="left:290px;background:#58a6ff"></i><i style="left:320px;background:#ffd33d"></i><i style="left:350px;background:#3fb950"></i></div>
    <div class="cur" style="left:${st.cx}px;top:${st.cy}px"></div></div>`;
}
const screen=(x,y,w,h,inner,extra='')=>`<div class="a frame" style="left:${x}px;top:${y}px;width:${w+20}px;height:${h+20}px;${extra}"><div class="scr" style="width:${w}px;height:${h}px">${inner}</div></div>`;

function control(t){
  const msg="Running late, start without me";
  const st={open:seg(t,1.5,1.9),text:msg.slice(0,Math.floor(msg.length*clamp((t-2.7)/2.6))),x:150,y:70,cx:330,cy:250};
  // pointer: to icon, to window title, then drag
  let k=seg(t,.4,1.3); st.cx=mix(330,70,k); st.cy=mix(250,52,k);
  k=seg(t,5.6,6.4); if(t>5.6){st.cx=mix(70,330,k); st.cy=mix(52,90,k)}
  k=seg(t,6.6,8.2); st.x+=90*k; st.y+=40*k; st.cx+=90*k; st.cy+=40*k;
  const S=.75, P=.45;
  const down=(t>1.3&&t<1.6)||(t>6.45&&t<8.25);
  const show=down||(t>.4&&t<1.6)||(t>5.6&&t<8.3);
  const cap=t<2.5?"Tap on your phone":t<5.5?"Type on your phone":"Drag a window";
  return `<div class="a cap" style="top:16px">${cap}</div>
   <div class="a label" style="left:20px;top:62px">Your Windows PC</div>
   ${screen(20,84,480,270,desk(st,S))}
   <div class="a" style="left:225px;top:376px;width:90px;height:22px;background:#3d444d;border-radius:0 0 8px 8px"></div>
   <div class="a label" style="left:540px;top:192px">Your phone</div>
   ${screen(540,216,288,162,desk(st,P)+(show?`<div class="touch" style="left:${st.cx*P}px;top:${st.cy*P}px;opacity:${down?1:.5}"></div>`:''),'border-radius:24px')}
   <div class="a note">Illustration of remote control, not a screen recording</div>`;
}

function connect(t){
  // 0-1s tap, 1-5.6s timeline slowed 20x, then live
  const ms=Math.max(0,Math.min(D.first,(t-1.2)*1000/20)), live=t>=6.8;
  if(!live){
    const step=(label,at)=>{const ok=ms>=at;return `<div style="display:flex;justify-content:space-between;font-size:22px;margin:17px 0;color:${ok?'#e6edf3':'#6e7681'}"><span><span style="color:${ok?'#3fb950':'#30363d'}">●</span>&nbsp; ${label}</span><span>${ok?at+' ms':'…'}</span></div>`};
    const press=t>.6&&t<1.2;
    return `<div class="a cap" style="top:22px">${t<1.2?'Tap Live View':'Connecting'}</div>
     <div class="a frame" style="left:190px;top:76px;width:480px;height:366px;border-radius:28px;padding:30px 44px">
     ${t<1.2?`<div style="margin:115px auto 0;width:220px;padding:18px;text-align:center;font-size:26px;font-weight:700;border-radius:14px;background:#1f6feb;transform:scale(${press?.93:1})">Live View</div>${press?'<div class="touch" style="left:240px;top:170px"></div>':''}`
     :`<div style="font-size:54px;font-weight:700;text-align:center;font-variant-numeric:tabular-nums">${Math.round(ms)} ms</div>
       <div class="label" style="text-align:center;margin-bottom:12px">shown 20× slower than real time</div>
       ${step('Host answered',D.ans)}${step('Secure link up',D.con)}${step('First frame on screen',D.first)}`}</div>
     <div class="a note">Illustration · medians of 10 runs on one machine (loopback), not over the internet</div>`;
  }
  const u=t-6.8, st={open:1,text:"Build finished ✔",x:150+120*Math.sin(u*1.5),y:75+35*Math.sin(u*3),cx:0,cy:0};
  st.cx=st.x+230; st.cy=st.y+22;
  const stat=(v,l)=>`<div style="width:190px;text-align:center"><div style="font-size:30px;font-weight:700">${v}</div><div class="label">${l}</div></div>`;
  return `${screen(150,14,540,304,desk(st,540/640),'opacity:'+seg(t,6.8,7.2)+';border-radius:24px')}
   <div class="a" style="left:45px;top:360px;width:770px;display:flex;justify-content:space-between">
   ${stat(D.fps+' FPS','1280×720 stream')}${stat(D.mbps+' Mbps','15 Mbps cap')}${stat(D.enc+' ms','host encode time')}${stat(D.drop,'dropped in 10 s')}</div>
   <div class="a note">Illustration · measured on one machine (loopback) with a motion test page</div>`;
}
window.render=(name,t)=>{document.body.innerHTML=name==='control'?control(t):connect(t)};
</script>""".replace("__DATA__", json.dumps(D))

FPS = 12
with sync_playwright() as p:
    b = p.chromium.launch()
    pg = b.new_page(viewport={"width": 860, "height": 484})
    pg.set_content(PAGE)
    pg.evaluate("document.fonts.ready")
    for name, file, dur in [("control", "demo.gif", 9.5), ("connect", "live-demo.gif", 11.0)]:
        frames = []
        for i in range(int(dur * FPS)):
            pg.evaluate("([n,t]) => render(n,t)", [name, i / FPS])
            frames.append(Image.open(io.BytesIO(pg.screenshot())).convert("RGB"))
        # one shared palette stops colour flicker between frames
        sheet = Image.new("RGB", (860, 484 * 4))
        for j, k in enumerate([0, len(frames)//3, 2*len(frames)//3, len(frames)-1]):
            sheet.paste(frames[k], (0, 484 * j))
        pal = sheet.quantize(colors=255, method=Image.Quantize.MEDIANCUT)
        q = [f.quantize(palette=pal, dither=Image.Dither.NONE) for f in frames]
        ms = [80] * len(q); ms[-1] = 1500
        q[0].save(out / file, save_all=True, append_images=q[1:], duration=ms, loop=0, optimize=True)
        pick = Image.new("RGB", (860, 484 * 4), "red")
        for j, k in enumerate([int(.8*FPS), int(3.5*FPS), int(5*FPS) if name=="control" else int(6.4*FPS), int(9*FPS)]):
            pick.paste(frames[k], (0, 484 * j))
        pick.save(out / f"check_{name}.png")
        print(file, len(q), (out / file).stat().st_size)
    b.close()
