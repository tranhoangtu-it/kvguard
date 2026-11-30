const SCENES = {
  mcpOrder: {
    prev: JSON.stringify({ tools: [{ name: "search_docs", parameters: { query: "string", limit: "number" } }, { name: "read_file", parameters: { path: "string" } }] }, null, 2),
    curr: JSON.stringify({ tools: [{ name: "read_file", parameters: { path: "string" } }, { name: "search_docs", parameters: { limit: "number", query: "string" } }] }, null, 2),
  },
  timestamp: {
    prev: JSON.stringify({ system: [{ type: "text", text: "You are a helpful coding assistant.\nCurrent time: 2026-11-30T07:10:02Z" }], messages: [{ role: "user", content: "Explain KV cache misses" }] }, null, 2),
    curr: JSON.stringify({ system: [{ type: "text", text: "You are a helpful coding assistant.\nCurrent time: 2026-11-30T07:11:45Z" }], messages: [{ role: "user", content: "Explain KV cache misses" }] }, null, 2),
  },
  billing: {
    prev: JSON.stringify({ system: ["x-anthropic-billing-header: cc_version=2.1; cch=a1b2c;", "Follow repo conventions."], messages: [{ role: "user", content: "Run tests" }] }, null, 2),
    curr: JSON.stringify({ system: ["x-anthropic-billing-header: cc_version=2.1; cch=9f8e7;", "Follow repo conventions."], messages: [{ role: "user", content: "Run tests" }] }, null, 2),
  },
};

const prevEl = document.getElementById("turnPrev");
const currEl = document.getElementById("turnCurr");
const statusEl = document.getElementById("diffStatus");
const previewEl = document.getElementById("healedPreview");

function canonicalizeValue(v) {
  if (Array.isArray(v)) {
    const mapped = v.map(canonicalizeValue);
    if (mapped.every((x) => x && typeof x === "object" && typeof x.name === "string")) {
      return [...mapped].sort((a, b) => a.name.localeCompare(b.name));
    }
    return mapped;
  }
  if (v && typeof v === "object") {
    const out = {};
    for (const k of Object.keys(v).sort()) {
      out[k] = canonicalizeValue(v[k]);
    }
    return out;
  }
  if (typeof v === "string") {
    return v
      .replace(/x-anthropic-billing-header:[^\n]*/gi, "")
      .replace(/Current time:\s*\d{4}-\d{2}-\d{2}T[0-9:.]+Z/gi, "Current time: <PINNED_SESSION_HOUR>")
      .trim();
  }
  return v;
}

function findDivergence(a, b) {
  const min = Math.min(a.length, b.length);
  for (let i = 0; i < min; i++) {
    if (a[i] !== b[i]) {
      const line = a.slice(0, i).split("\n").length;
      const excerpt = b.slice(Math.max(0, i - 16), i + 28).replace(/\n/g, " ");
      return { offset: i, line, excerpt };
    }
  }
  if (a.length !== b.length) return { offset: min, line: a.slice(0, min).split("\n").length, excerpt: "<length changed>" };
  return null;
}

function runDiff() {
  previewEl.hidden = true;
  const div = findDivergence(prevEl.value, currEl.value);
  if (!div) {
    statusEl.className = "status-box ok";
    statusEl.textContent = "100% PREFIX HIT — Turn N starts with byte-identical prefix to Turn N-1.";
    return;
  }
  const approxTok = Math.max(1, Math.round(div.offset / 4));
  statusEl.className = "status-box bust";
  statusEl.textContent = `PREFIX BUST at byte ${div.offset} (line ${div.line}, ~token #${approxTok}) -> near "${div.excerpt}"`;
}

function runHeal() {
  try {
    const prevClean = JSON.stringify(canonicalizeValue(JSON.parse(prevEl.value)), null, 2);
    const currClean = JSON.stringify(canonicalizeValue(JSON.parse(currEl.value)), null, 2);
    const div = findDivergence(prevClean, currClean);
    previewEl.hidden = false;
    previewEl.textContent = currClean;
    if (!div) {
      statusEl.className = "status-box ok";
      statusEl.textContent = "HEALED — Canonicalized tools[] / volatile headers match byte-for-byte between turns.";
    } else {
      statusEl.className = "status-box bust";
      statusEl.textContent = `HEALED PARTIAL — First divergence moved to byte ${div.offset} (line ${div.line}).`;
    }
  } catch (err) {
    statusEl.className = "status-box bust";
    statusEl.textContent = `Parse JSON error: ${err instanceof Error ? err.message : String(err)}`;
  }
}

function updateCalc() {
  const sel = document.getElementById("modelSelect");
  const opt = sel.options[sel.selectedIndex];
  const rateWrite = Number(opt.getAttribute("data-write")) || 3.0;
  const rateRead = Number(opt.getAttribute("data-read")) || 0.3;
  const tokens = Math.max(0, Number(document.getElementById("tokensInput").value) || 0);
  const busts = Math.max(0, Number(document.getElementById("bustsInput").value) || 0);
  const devs = Math.max(1, Number(document.getElementById("devsInput").value) || 1);

  const singleBustUsd = (tokens / 1_000_000) * Math.max(0, rateWrite - rateRead);
  const dailyWasteUsd = singleBustUsd * busts * devs;
  const monthlySavedUsd = dailyWasteUsd * 22;

  document.getElementById("kpiTurnWaste").textContent = `$${singleBustUsd.toFixed(3)}`;
  document.getElementById("kpiDailyWaste").textContent = `$${dailyWasteUsd.toFixed(2)}`;
  document.getElementById("kpiMonthlySaved").textContent = `$${monthlySavedUsd.toFixed(0)}`;
}

for (const btn of document.querySelectorAll("[data-scene]")) {
  btn.addEventListener("click", () => {
    const key = btn.getAttribute("data-scene");
    for (const b of document.querySelectorAll("[data-scene]")) b.classList.toggle("active", b === btn);
    prevEl.value = SCENES[key].prev;
    currEl.value = SCENES[key].curr;
    runDiff();
  });
}

for (const id of ["modelSelect", "tokensInput", "bustsInput", "devsInput"]) {
  document.getElementById(id).addEventListener("input", updateCalc);
}

document.getElementById("inspectBtn").addEventListener("click", runDiff);
document.getElementById("healBtn").addEventListener("click", runHeal);
document.getElementById("copyBrew").addEventListener("click", async () => {
  await navigator.clipboard.writeText("brew tap tranhoangtu-it/tap https://github.com/tranhoangtu-it/homebrew-tap && brew install kvguard");
  const b = document.getElementById("copyBrew");
  b.textContent = "Copied!";
  setTimeout(() => { b.textContent = "Copy"; }, 1200);
});

prevEl.value = SCENES.mcpOrder.prev;
currEl.value = SCENES.mcpOrder.curr;
runDiff();
updateCalc();
