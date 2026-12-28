import{X as i,a6 as d,b as h,B as b,k as g,a7 as p}from"./CGf8cNtu.js";import{l as v}from"./D_XqeaPQ.js";function _(e,t,r=t){var a=new WeakSet;v(e,"input",async o=>{var n=o?e.defaultValue:e.value;if(n=c(e)?u(n):n,r(n),i!==null&&a.add(i),await d(),n!==(n=t())){var f=e.selectionStart,s=e.selectionEnd,m=e.value.length;if(e.value=n??"",s!==null){var l=e.value.length;f===s&&s===m&&l>m?(e.selectionStart=l,e.selectionEnd=l):(e.selectionStart=f,e.selectionEnd=Math.min(s,l))}}}),(g&&e.defaultValue!==e.value||h(t)==null&&e.value)&&(r(c(e)?u(e.value):e.value),i!==null&&a.add(i)),b(()=>{var o=t();e===document.activeElement&&a.has(p)||c(e)&&o===u(e.value)||e.type==="date"&&!o&&!e.value||o!==e.value&&(e.value=o??"")})}function c(e){var t=e.type;return t==="number"||t==="range"}function u(e){return e===""?null:+e}async function $(e){const t=await fetch("/api/public/status",{cache:"no-store",signal:e});if(!t.ok)throw new Error(`Gateway status unavailable (HTTP ${t.status})`);return t.json()}async function k(e){const t=await fetch("/api/auth/status",{cache:"no-store",signal:e});return t.ok?t.json():null}async function M(e){const t=await fetch("/api/models/test",{method:"POST",headers:{"Content-Type":"application/json"},body:JSON.stringify({model:e,kind:"llm"})});let r=null;try{r=await t.json()}catch{r=null}return t.ok?{ok:!!((r==null?void 0:r.ok)??(r==null?void 0:r.valid)),status:(r==null?void 0:r.status)??t.status,latencyMs:(r==null?void 0:r.latencyMs)??0,error:(r==null?void 0:r.error)??null,note:(r==null?void 0:r.note)??null}:{ok:!1,status:t.status,latencyMs:(r==null?void 0:r.latencyMs)??0,error:(r==null?void 0:r.error)||`HTTP ${t.status}`,note:null}}function C(e){return e==null||Number.isNaN(Number(e))?"0":Number(e).toLocaleString()}function w(e){if(!e||typeof e!="number"||e<=0)return"—";if(e>=1e6){const t=e/1e6;return`${Number.isInteger(t)?t:t.toFixed(1)}M`}if(e>=1e3){const t=e/1e3;return`${Number.isInteger(t)?t:t.toFixed(0)}K`}return String(e)}function A(e){const t=Math.max(0,Math.floor(Number(e)||0)),r=Math.floor(t/86400),a=Math.floor(t%86400/3600),o=Math.floor(t%3600/60),n=t%60;return r>0?`${r}d ${a}h`:a>0?`${a}h ${o}m`:o>0?`${o}m ${String(n).padStart(2,"0")}s`:`${n}s`}function N(e){const t=Math.max(0,Math.ceil((Number(e)||0)/1e3)),r=Math.floor(t/3600),a=Math.floor(t%3600/60),o=t%60;return r>0?`${r}h ${String(a).padStart(2,"0")}m`:a>0?`${a}m ${String(o).padStart(2,"0")}s`:`${o}s`}function O(e,t){if(!e)return null;if(e.cooldownUntil){const r=Date.parse(e.cooldownUntil)-t;return Number.isFinite(r)?Math.max(0,r):e.remainingMs??null}return e.remainingMs??null}function x(e){switch(e){case"operational":return{label:"All Systems Operational",shortLabel:"Operational",variant:"success",dotClass:"bg-emerald-500",pulse:!0};case"partial":return{label:"Partial Degradation",shortLabel:"Partial",variant:"warning",dotClass:"bg-amber-500",pulse:!1};case"degraded":return{label:"Service Degraded",shortLabel:"Degraded",variant:"error",dotClass:"bg-red-500",pulse:!1};case"unconfigured":return{label:"Catalog Mode",shortLabel:"Catalog",variant:"info",dotClass:"bg-blue-500",pulse:!1};default:return{label:"Connecting",shortLabel:"Connecting",variant:"default",dotClass:"bg-gray-400",pulse:!1}}}function I(e){switch(e){case"operational":return{label:"Operational",variant:"success",dotClass:"bg-emerald-500"};case"cooldown":return{label:"Cooldown",variant:"warning",dotClass:"bg-amber-500"};case"degraded":return{label:"Degraded",variant:"error",dotClass:"bg-red-500"};default:return{label:"Catalog",variant:"default",dotClass:"bg-gray-400"}}}function P(e,t="http://localhost:20128"){const r=String(t||"http://localhost:20128").replace(/\/+$/,""),a=String(e||"");return{curl:`curl ${r}/v1/chat/completions \\
  -H "Content-Type: application/json" \\
  -H "Authorization: Bearer sk-9router-local" \\
  -d '{
    "model": "${a}",
    "stream": false,
    "messages": [
      {"role": "user", "content": "Hello from 9Router"}
    ]
  }'`,openaiPython:`from openai import OpenAI

client = OpenAI(
    base_url="${r}/v1",
    api_key="sk-9router-local",
)

resp = client.chat.completions.create(
    model="${a}",
    messages=[{"role": "user", "content": "Hello from 9Router"}],
    stream=True,
)
for chunk in resp:
    print(chunk.choices[0].delta.content or "", end="")`,openaiJs:`import OpenAI from "openai";

const client = new OpenAI({
  baseURL: "${r}/v1",
  apiKey: "sk-9router-local",
});

const resp = await client.chat.completions.create({
  model: "${a}",
  messages: [{ role: "user", content: "Hello from 9Router" }],
});
console.log(resp.choices[0].message.content);`,anthropic:`import anthropic

client = anthropic.Anthropic(
    base_url="${r}",
    api_key="sk-9router-local",
)

msg = client.messages.create(
    model="${a}",
    max_tokens=512,
    messages=[{"role": "user", "content": "Hello from 9Router"}],
)
print(msg.content[0].text)`}}function E(e="http://localhost:20128"){const t=String(e||"http://localhost:20128").replace(/\/+$/,"");return[`export OPENAI_BASE_URL="${t}/v1"`,'export OPENAI_API_KEY="sk-9router-local"',`export ANTHROPIC_BASE_URL="${t}"`,'export ANTHROPIC_API_KEY="sk-9router-local"'].join(`
`)}export{_ as a,P as b,k as c,C as d,A as e,$ as f,E as g,x as h,w as i,I as j,O as k,N as l,M as p};
