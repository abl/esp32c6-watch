export const page = (nonce) => `<!doctype html><html lang="en"><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1"><title>Watch WiFi</title>
<style nonce="${nonce}">
:root{color-scheme:light dark}body{font:16px/1.5 system-ui;max-width:36rem;margin:2rem auto;padding:0 1rem}
h1{font-size:1.4rem}ul{list-style:none;padding:0}li{display:flex;gap:.5rem;align-items:center;padding:.6rem 0;border-bottom:1px solid #8884}
li span{flex:1;overflow-wrap:anywhere;white-space:pre-wrap}small{opacity:.7}form{display:grid;gap:.6rem;margin-top:1.5rem}
input,button{font:inherit;padding:.5rem .7rem;border-radius:.4rem;border:1px solid #8888}button{cursor:pointer}#msg{min-height:1.5em}
label{display:grid;gap:.2rem}.row{display:flex;gap:.5rem}
</style>
<h1>Watch WiFi networks</h1><p><small>Watches pick up changes the next time they connect. They join the strongest network listed here.</small></p>
<ul id="list"></ul><p id="msg" role="status"></p>
<form id="f"><strong id="title">Add a network</strong>
<label>Network name (SSID)<input id="ssid" required autocomplete="off" autocapitalize="none" spellcheck="false"></label>
<label>Password<input id="psk" type="password" autocomplete="new-password"><small id="hint"></small></label>
<label class="row"><span><input id="open" type="checkbox"> Open network, no password</span></label>
<div class="row"><button id="save">Save</button><button type="button" id="cancel" hidden>Cancel</button></div></form>
<script nonce="${nonce}">
const $=(i)=>document.getElementById(i);let editing;
const api=async(method,body)=>{const r=await fetch("/admin/api/networks",{method,headers:body?{"Content-Type":"application/json"}:{},body:body&&JSON.stringify(body)});
const j=await r.json().catch(()=>({error:"Signed out or offline. Reload the page."}));if(!r.ok)throw Error(j.error||"Failed");return j};
const say=(t)=>{$("msg").textContent=t};
function edit(n){editing=n?.id;$("title").textContent=n?"Edit "+n.ssid:"Add a network";$("ssid").value=n?.ssid??"";$("psk").value="";$("open").checked=!!n?.open;
$("hint").textContent=n&&!n.open?"Leave empty to keep the current password.":"8 to 63 characters.";$("cancel").hidden=!n;$("psk").disabled=$("open").checked}
const btn=(t,f)=>{const b=document.createElement("button");b.textContent=t;b.onclick=f;return b};
async function load(){const l=await api("GET");$("list").replaceChildren(...l.map((n)=>{const li=document.createElement("li"),s=document.createElement("span");
s.textContent=n.ssid+(n.open?"  (open)":"");li.append(s,btn("Edit",()=>{edit(n);$("ssid").focus()}),btn("Delete",async()=>{if(!confirm("Delete "+n.ssid+"?"))return;
try{await api("DELETE",{id:n.id});if(editing===n.id)edit();await load();say("Deleted.")}catch(e){say(e.message)}}));return li}));if(!l.length)say("No networks yet.")}
$("open").onchange=()=>{$("psk").disabled=$("open").checked};$("cancel").onclick=()=>edit();
$("f").onsubmit=async(e)=>{e.preventDefault();const psk=$("open").checked?"":$("psk").value||undefined;
if(psk===undefined&&!editing)return say("Enter a password, or tick Open network.");
try{await api("PUT",{id:editing,ssid:$("ssid").value,psk});edit();await load();say("Saved.")}catch(x){say(x.message)}};
edit();load().catch((e)=>say(e.message));
</script>`;
