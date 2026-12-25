export const page = (nonce) => `<!doctype html><html lang="en"><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1"><title>Watch Fleet</title>
<style nonce="${nonce}">
:root{color-scheme:light dark}body{font:16px/1.5 system-ui;max-width:42rem;margin:2rem auto;padding:0 1rem}
h1{font-size:1.4rem}h2{font-size:1.15rem;margin-top:2rem;border-top:1px solid #8884;padding-top:1.2rem}
ul{list-style:none;padding:0}li{display:flex;gap:.5rem;align-items:center;padding:.6rem 0;border-bottom:1px solid #8884}
li span{flex:1;overflow-wrap:anywhere;white-space:pre-wrap}small{opacity:.7}form{display:grid;gap:.6rem;margin-top:1rem}
input,select,button{font:inherit;padding:.5rem .7rem;border-radius:.4rem;border:1px solid #8888}button{cursor:pointer}
.status{min-height:1.5em}label{display:grid;gap:.2rem}.row{display:flex;gap:.5rem;align-items:center}
.meta{font-size:.85rem;opacity:.75}
</style>
<h1>Watch WiFi networks</h1><p><small>Watches pick up changes the next time they connect. They join the strongest network listed here.</small></p>
<ul id="list"></ul><p id="msg" class="status" role="status"></p>
<form id="f"><strong id="title">Add a network</strong>
<label>Network name (SSID)<input id="ssid" required autocomplete="off" autocapitalize="none" spellcheck="false"></label>
<label>Password<input id="psk" type="password" autocomplete="new-password"><small id="hint"></small></label>
<label class="row"><span><input id="open" type="checkbox"> Open network, no password</span></label>
<div class="row"><button id="save">Save</button><button type="button" id="cancel" hidden>Cancel</button></div></form>

<h2>Watches &amp; OTA</h2>
<p class="meta">Active OTA build: <strong id="ota">none</strong> <button type="button" id="refresh">Refresh</button></p>
<ul id="devices"></ul>

<h2>Notifications</h2>
<form id="nf">
<label>Target<select id="ntarget"><option value="*">All watches</option></select></label>
<label>Title (max 32)<input id="ntitle" maxlength="32" required></label>
<label>Body (max 96)<input id="nbody" maxlength="96"></label>
<div class="row"><button>Send notification</button><button type="button" id="nclear">Clear log</button></div>
</form>
<p id="nmsg" class="status" role="status"></p>
<ul id="notifs"></ul>

<script nonce="${nonce}">
const $=(i)=>document.getElementById(i);let editing;
const api=async(path,method,body)=>{const r=await fetch(path,{method,headers:body?{"Content-Type":"application/json"}:{},body:body&&JSON.stringify(body)});
const j=await r.json().catch(()=>({error:"Signed out or offline. Reload the page."}));if(!r.ok)throw Error(j.error||"Failed");return j};
const say=(t)=>{$("msg").textContent=t};
const nsay=(t)=>{$("nmsg").textContent=t};
function edit(n){editing=n?.id;$("title").textContent=n?"Edit "+n.ssid:"Add a network";$("ssid").value=n?.ssid??"";$("psk").value="";$("open").checked=!!n?.open;
$("hint").textContent=n&&!n.open?"Leave empty to keep the current password.":"8 to 63 characters.";$("cancel").hidden=!n;$("psk").disabled=$("open").checked}
const btn=(t,f)=>{const b=document.createElement("button");b.textContent=t;b.onclick=f;return b};
async function load(){const l=await api("/admin/api/networks","GET");$("list").replaceChildren(...l.map((n)=>{const li=document.createElement("li"),s=document.createElement("span");
s.textContent=n.ssid+(n.open?"  (open)":"");li.append(s,btn("Edit",()=>{edit(n);$("ssid").focus()}),btn("Delete",async()=>{if(!confirm("Delete "+n.ssid+"?"))return;
try{await api("/admin/api/networks","DELETE",{id:n.id});if(editing===n.id)edit();await load();say("Deleted.")}catch(e){say(e.message)}}));return li}));if(!l.length)say("No networks yet.")}
const ago=(ms)=>{const s=Math.max(0,Math.floor((Date.now()-ms)/1000));return s<60?s+"s ago":s<3600?Math.floor(s/60)+"m ago":s<86400?Math.floor(s/3600)+"h ago":Math.floor(s/86400)+"d ago"};
async function loadFleet(){
  const d=await api("/admin/api/fleet","GET");
  $("ota").textContent=d.otaDefault||"none";
  const sel=$("ntarget"),cur=sel.value;
  sel.replaceChildren(new Option("All watches","*"),...d.devices.map((w)=>new Option(w.sigil,w.sigil)));
  if([...sel.options].some((o)=>o.value===cur))sel.value=cur;
  $("devices").replaceChildren(...(d.devices.length?d.devices.map((w)=>{
    const li=document.createElement("li"),s=document.createElement("span");
    s.textContent=w.sigil+"  ·  "+w.batt+"%"+(w.chg?" (chg)":"")+"  ·  build "+w.build+"  ·  v"+w.fw+"  ·  "+ago(w.last_seen);
    li.append(s);return li;
  }):[(()=>{const li=document.createElement("li");li.textContent="No watches have synced yet.";return li})()]));
  $("notifs").replaceChildren(...d.notifications.map((n)=>{
    const li=document.createElement("li"),s=document.createElement("span");
    s.textContent="#"+n.id+" ["+n.target+"] "+n.title+(n.body?" — "+n.body:"")+"  ("+ago(n.created_at)+")";
    li.append(s);return li;
  }));
}
$("open").onchange=()=>{$("psk").disabled=$("open").checked};$("cancel").onclick=()=>edit();
$("f").onsubmit=async(e)=>{e.preventDefault();const psk=$("open").checked?"":$("psk").value||undefined;
if(psk===undefined&&!editing)return say("Enter a password, or tick Open network.");
try{await api("/admin/api/networks","PUT",{id:editing,ssid:$("ssid").value,psk});edit();await load();say("Saved.")}catch(x){say(x.message)}};
$("refresh").onclick=()=>loadFleet().catch((e)=>nsay(e.message));
$("nf").onsubmit=async(e)=>{e.preventDefault();try{await api("/admin/api/notify","POST",{target:$("ntarget").value,title:$("ntitle").value,body:$("nbody").value});
$("ntitle").value="";$("nbody").value="";await loadFleet();nsay("Queued for next sync.")}catch(x){nsay(x.message)}};
$("nclear").onclick=async()=>{if(!confirm("Clear notification log?"))return;try{await api("/admin/api/notifications","DELETE");await loadFleet();nsay("Cleared.")}catch(x){nsay(x.message)}};
edit();load().catch((e)=>say(e.message));loadFleet().catch((e)=>nsay(e.message));
</script>`;
