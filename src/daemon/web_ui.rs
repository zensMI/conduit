//! Embedded single-file Web UI dashboard (`DASHBOARD_HTML`) and static HTML
//! FinOps report generator (`conduit report`).

/// Self-contained single-file HTML/CSS/JS dashboard served by the Conduit HTTP daemon.
///
/// Queries `/healthz`, `/api/status`, `/api/skills`, and `/api/metrics` directly from
/// the same origin without any external runtime dependencies.
pub const DASHBOARD_HTML: &str = r##"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>Conduit Meta-MCP Dashboard</title>
  <style>
    :root {
      --bg: #0b1020;
      --panel: #131a2e;
      --panel-alt: #19233d;
      --border: #263252;
      --text: #e8edf7;
      --muted: #93a1be;
      --accent: #38bdf8;
      --ok: #22c55e;
      --warn: #f59e0b;
      --err: #ef4444;
      --mono: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
      --sans: system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
    }
    * { box-sizing: border-box; }
    body {
      margin: 0;
      font-family: var(--sans);
      background: var(--bg);
      color: var(--text);
      line-height: 1.5;
    }
    header {
      display: flex;
      flex-wrap: wrap;
      align-items: center;
      justify-content: space-between;
      gap: 1rem;
      padding: 1.1rem 1.75rem;
      border-bottom: 1px solid var(--border);
      background: rgba(19, 26, 46, 0.92);
      position: sticky;
      top: 0;
      z-index: 10;
      backdrop-filter: blur(8px);
    }
    .brand {
      display: flex;
      align-items: center;
      gap: 0.75rem;
    }
    .logo {
      width: 34px;
      height: 34px;
      border-radius: 8px;
      background: linear-gradient(135deg, #0284c7, #38bdf8);
      display: grid;
      place-items: center;
      font-weight: 800;
      color: #04101f;
      font-family: var(--mono);
    }
    .brand h1 {
      margin: 0;
      font-size: 1.15rem;
      letter-spacing: 0.02em;
    }
    .brand small {
      color: var(--muted);
      display: block;
      font-size: 0.78rem;
    }
    .controls {
      display: flex;
      align-items: center;
      gap: 0.6rem;
      flex-wrap: wrap;
    }
    .pill {
      display: inline-flex;
      align-items: center;
      gap: 0.45rem;
      padding: 0.3rem 0.75rem;
      border-radius: 999px;
      font-size: 0.8rem;
      font-weight: 600;
      background: var(--panel-alt);
      border: 1px solid var(--border);
    }
    .dot {
      width: 8px;
      height: 8px;
      border-radius: 50%;
      background: var(--warn);
    }
    .dot.ok { background: var(--ok); }
    .dot.err { background: var(--err); }
    input, button {
      background: var(--panel-alt);
      color: var(--text);
      border: 1px solid var(--border);
      border-radius: 6px;
      padding: 0.42rem 0.7rem;
      font-size: 0.85rem;
    }
    button {
      cursor: pointer;
      font-weight: 600;
    }
    button:hover { border-color: var(--accent); color: var(--accent); }
    main {
      max-width: 1220px;
      margin: 0 auto;
      padding: 1.5rem 1.75rem 2.5rem;
      display: grid;
      gap: 1.25rem;
    }
    .kpis {
      display: grid;
      grid-template-columns: repeat(auto-fit, minmax(200px, 1fr));
      gap: 1rem;
    }
    .card {
      background: var(--panel);
      border: 1px solid var(--border);
      border-radius: 10px;
      padding: 1rem 1.15rem;
    }
    .kpi-label {
      color: var(--muted);
      font-size: 0.78rem;
      text-transform: uppercase;
      letter-spacing: 0.06em;
    }
    .kpi-value {
      font-size: 1.65rem;
      font-weight: 700;
      margin-top: 0.25rem;
      font-family: var(--mono);
    }
    .grid-2 {
      display: grid;
      grid-template-columns: repeat(auto-fit, minmax(420px, 1fr));
      gap: 1.25rem;
    }
    .card h2 {
      margin: 0 0 0.85rem;
      font-size: 1rem;
      display: flex;
      justify-content: space-between;
      align-items: center;
    }
    table {
      width: 100%;
      border-collapse: collapse;
      font-size: 0.87rem;
    }
    th, td {
      text-align: left;
      padding: 0.52rem 0.45rem;
      border-bottom: 1px solid var(--border);
    }
    th {
      color: var(--muted);
      font-weight: 600;
      font-size: 0.76rem;
      text-transform: uppercase;
    }
    .mono { font-family: var(--mono); }
    .tag {
      display: inline-block;
      padding: 0.12rem 0.5rem;
      border-radius: 999px;
      font-size: 0.74rem;
      background: var(--panel-alt);
      border: 1px solid var(--border);
      color: var(--accent);
    }
    pre {
      margin: 0;
      background: var(--bg);
      border: 1px solid var(--border);
      border-radius: 8px;
      padding: 0.85rem;
      font-family: var(--mono);
      font-size: 0.78rem;
      overflow-x: auto;
      max-height: 260px;
      color: #cbd5e1;
    }
    .muted { color: var(--muted); font-size: 0.85rem; }
  </style>
</head>
<body>
  <header>
    <div class="brand">
      <div class="logo">C</div>
      <div>
        <h1>Conduit Meta-MCP Hub</h1>
        <small>Live Daemon Telemetry, Active MCPs &amp; Skill Catalog</small>
      </div>
    </div>
    <div class="controls">
      <span class="pill"><span id="health-dot" class="dot"></span><span id="health-text">Checking...</span></span>
      <input id="token-input" type="password" placeholder="Bearer token (optional)" aria-label="Bearer token">
      <button id="refresh-btn" type="button">Refresh</button>
    </div>
  </header>

  <main>
    <section class="kpis">
      <div class="card">
        <div class="kpi-label">Active MCPs</div>
        <div id="kpi-mcps" class="kpi-value">-</div>
      </div>
      <div class="card">
        <div class="kpi-label">Indexed Skills</div>
        <div id="kpi-skills" class="kpi-value">-</div>
      </div>
      <div class="card">
        <div class="kpi-label">Total Tool Calls</div>
        <div id="kpi-calls" class="kpi-value">-</div>
      </div>
      <div class="card">
        <div class="kpi-label">Tokens Saved</div>
        <div id="kpi-tokens" class="kpi-value">-</div>
      </div>
    </section>

    <section class="grid-2">
      <div class="card">
        <h2>Active MCP Servers</h2>
        <table>
          <thead>
            <tr><th>Server</th><th>Status</th><th>Tools</th><th>Calls</th></tr>
          </thead>
          <tbody id="mcps-body">
            <tr><td colspan="4" class="muted">Loading /api/status...</td></tr>
          </tbody>
        </table>
      </div>

      <div class="card">
        <h2>
          <span>Skills</span>
          <input id="skill-filter" type="search" placeholder="Filter skills...">
        </h2>
        <table>
          <thead>
            <tr><th>Skill</th><th>Category</th><th>Source</th></tr>
          </thead>
          <tbody id="skills-body">
            <tr><td colspan="3" class="muted">Loading /api/skills...</td></tr>
          </tbody>
        </table>
      </div>
    </section>

    <section class="card">
      <h2>Metrics Snapshot (<span class="mono">/api/metrics</span>)</h2>
      <pre id="metrics-pre">Loading /api/metrics...</pre>
    </section>
  </main>

  <script>
    const tokenInput = document.getElementById("token-input");
    const savedToken = sessionStorage.getItem("conduit_token") || "";
    if (savedToken) tokenInput.value = savedToken;
    tokenInput.addEventListener("change", () => {
      sessionStorage.setItem("conduit_token", tokenInput.value.trim());
    });

    let cachedSkills = [];

    function authHeaders() {
      const tok = tokenInput.value.trim();
      return tok ? { Authorization: "Bearer " + tok } : {};
    }

    function el(tag, text, cls) {
      const node = document.createElement(tag);
      if (cls) node.className = cls;
      if (text !== undefined && text !== null) node.textContent = String(text);
      return node;
    }

    async function fetchJson(path) {
      const res = await fetch(path, { headers: authHeaders() });
      if (!res.ok) throw new Error(path + " -> HTTP " + res.status);
      const ct = res.headers.get("content-type") || "";
      return ct.includes("application/json") ? await res.json() : await res.text();
    }

    function renderSkills() {
      const body = document.getElementById("skills-body");
      const q = document.getElementById("skill-filter").value.trim().toLowerCase();
      body.textContent = "";
      const filtered = cachedSkills.filter((s) => {
        const name = (s.name || "").toLowerCase();
        const cat = (s.category || "").toLowerCase();
        return !q || name.includes(q) || cat.includes(q);
      });
      if (filtered.length === 0) {
        const tr = el("tr");
        const td = el("td", "No matching skills", "muted");
        td.colSpan = 3;
        tr.appendChild(td);
        body.appendChild(tr);
        return;
      }
      for (const s of filtered.slice(0, 100)) {
        const tr = el("tr");
        tr.appendChild(el("td", s.name || "-", "mono"));
        const catTd = el("td");
        catTd.appendChild(el("span", s.category || "general", "tag"));
        tr.appendChild(catTd);
        tr.appendChild(el("td", s.source || s.path || "-", "muted"));
        body.appendChild(tr);
      }
    }

    async function refreshAll() {
      const dot = document.getElementById("health-dot");
      const healthText = document.getElementById("health-text");
      try {
        const h = await fetchJson("/healthz");
        dot.className = "dot ok";
        healthText.textContent = (h && h.status ? h.status : "ok").toUpperCase();
      } catch (err) {
        dot.className = "dot err";
        healthText.textContent = "OFFLINE";
      }

      try {
        const st = await fetchJson("/api/status");
        const mcps = Array.isArray(st.mcps) ? st.mcps : (Array.isArray(st.servers) ? st.servers : []);
        document.getElementById("kpi-mcps").textContent = String(mcps.length);
        const body = document.getElementById("mcps-body");
        body.textContent = "";
        if (mcps.length === 0) {
          const tr = el("tr");
          const td = el("td", "No active MCP servers", "muted");
          td.colSpan = 4;
          tr.appendChild(td);
          body.appendChild(tr);
        } else {
          for (const m of mcps) {
            const tr = el("tr");
            tr.appendChild(el("td", m.name || "-", "mono"));
            tr.appendChild(el("td", m.status || "unknown"));
            tr.appendChild(el("td", m.tools_count ?? m.tools ?? 0, "mono"));
            tr.appendChild(el("td", m.calls ?? 0, "mono"));
            body.appendChild(tr);
          }
        }
      } catch (err) {
        document.getElementById("kpi-mcps").textContent = "-";
      }

      try {
        const sk = await fetchJson("/api/skills");
        cachedSkills = Array.isArray(sk) ? sk : (Array.isArray(sk.skills) ? sk.skills : []);
        document.getElementById("kpi-skills").textContent = String(cachedSkills.length);
        renderSkills();
      } catch (err) {
        document.getElementById("kpi-skills").textContent = "-";
      }

      try {
        const met = await fetchJson("/api/metrics");
        if (typeof met === "string") {
          document.getElementById("metrics-pre").textContent = met;
        } else {
          document.getElementById("kpi-calls").textContent = String(met.total_calls ?? "-");
          document.getElementById("kpi-tokens").textContent = String(met.tokens_saved ?? "-");
          document.getElementById("metrics-pre").textContent = JSON.stringify(met, null, 2);
        }
      } catch (err) {
        document.getElementById("metrics-pre").textContent = "Failed to load /api/metrics: " + err.message;
      }
    }

    document.getElementById("refresh-btn").addEventListener("click", refreshAll);
    document.getElementById("skill-filter").addEventListener("input", renderSkills);
    refreshAll();
    setInterval(refreshAll, 15000);
  </script>
</body>
</html>
"##;

/// Escapes special HTML characters (`&`, `<`, `>`, `"`, `'`) to prevent markup injection.
pub fn escape_html(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#x27;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

/// Generates a self-contained static HTML FinOps dashboard report (`conduit report`).
pub fn generate_html_report(
    title: &str,
    total_calls: u64,
    tokens_saved: u64,
    usd_saved: f64,
    top_tools: &[(String, u64, f64)],
) -> String {
    let safe_title = escape_html(title);
    let safe_usd = if usd_saved.is_finite() {
        usd_saved
    } else {
        0.0
    };
    let max_tool_calls = top_tools
        .iter()
        .map(|(_, calls, _)| *calls)
        .max()
        .unwrap_or(0)
        .max(1);

    let mut rows_html = String::new();
    if top_tools.is_empty() {
        rows_html.push_str(
            r#"<tr><td colspan="4" class="muted">No tool invocations recorded.</td></tr>"#,
        );
    } else {
        for (tool, calls, tool_usd) in top_tools {
            let safe_tool = escape_html(tool);
            let safe_tool_usd = if tool_usd.is_finite() { *tool_usd } else { 0.0 };
            let share_pct = if total_calls == 0 {
                0.0
            } else {
                (*calls as f64 / total_calls as f64) * 100.0
            };
            let bar_width = ((*calls as f64 / max_tool_calls as f64) * 100.0).clamp(0.0, 100.0);
            rows_html.push_str(&format!(
                r#"<tr>
  <td class="mono">{safe_tool}</td>
  <td class="mono">{calls}</td>
  <td>
    <div class="bar-wrap">
      <div class="bar-fill" style="width: {bar_width:.1}%"></div>
    </div>
    <span class="muted">{share_pct:.1}%</span>
  </td>
  <td class="mono">${safe_tool_usd:.2}</td>
</tr>
"#
            ));
        }
    }

    format!(
        r##"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>{safe_title}</title>
  <style>
    :root {{
      --bg: #0f172a;
      --panel: #1e293b;
      --border: #334155;
      --text: #f8fafc;
      --muted: #94a3b8;
      --accent: #38bdf8;
      --ok: #22c55e;
    }}
    * {{ box-sizing: border-box; }}
    body {{
      margin: 0;
      padding: 2rem 1.5rem;
      font-family: system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
      background: var(--bg);
      color: var(--text);
    }}
    .container {{ max-width: 960px; margin: 0 auto; }}
    header {{ margin-bottom: 1.75rem; }}
    h1 {{ margin: 0 0 0.25rem; font-size: 1.65rem; }}
    .subtitle {{ color: var(--muted); font-size: 0.9rem; }}
    .kpis {{
      display: grid;
      grid-template-columns: repeat(auto-fit, minmax(210px, 1fr));
      gap: 1rem;
      margin-bottom: 1.5rem;
    }}
    .card {{
      background: var(--panel);
      border: 1px solid var(--border);
      border-radius: 10px;
      padding: 1.1rem 1.25rem;
    }}
    .label {{
      color: var(--muted);
      font-size: 0.78rem;
      text-transform: uppercase;
      letter-spacing: 0.06em;
    }}
    .value {{
      margin-top: 0.3rem;
      font-size: 1.75rem;
      font-weight: 700;
      font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
      color: var(--ok);
    }}
    table {{ width: 100%; border-collapse: collapse; margin-top: 0.75rem; }}
    th, td {{
      text-align: left;
      padding: 0.65rem 0.5rem;
      border-bottom: 1px solid var(--border);
    }}
    th {{
      color: var(--muted);
      font-size: 0.76rem;
      text-transform: uppercase;
    }}
    .mono {{ font-family: ui-monospace, SFMono-Regular, Menlo, monospace; }}
    .muted {{ color: var(--muted); font-size: 0.85rem; }}
    .bar-wrap {{
      width: 140px;
      height: 8px;
      background: #0f172a;
      border-radius: 999px;
      overflow: hidden;
      display: inline-block;
      vertical-align: middle;
      margin-right: 0.5rem;
    }}
    .bar-fill {{
      height: 100%;
      background: linear-gradient(90deg, #0284c7, #38bdf8);
    }}
    footer {{
      margin-top: 1.5rem;
      color: var(--muted);
      font-size: 0.8rem;
      text-align: right;
    }}
  </style>
</head>
<body>
  <div class="container">
    <header>
      <h1>{safe_title}</h1>
      <div class="subtitle">Conduit Meta-MCP FinOps &amp; Tool Usage Report</div>
    </header>

    <section class="kpis">
      <div class="card">
        <div class="label">Total Calls</div>
        <div class="value">{total_calls}</div>
      </div>
      <div class="card">
        <div class="label">Tokens Saved</div>
        <div class="value">{tokens_saved}</div>
      </div>
      <div class="card">
        <div class="label">Estimated Cost Saved</div>
        <div class="value">${safe_usd:.2}</div>
      </div>
    </section>

    <section class="card">
      <h2>Top Tools</h2>
      <table>
        <thead>
          <tr><th>Tool</th><th>Calls</th><th>Share</th><th>USD Saved</th></tr>
        </thead>
        <tbody>
          {rows_html}
        </tbody>
      </table>
    </section>

    <footer>Generated by Conduit v{version}</footer>
  </div>
</body>
</html>
"##,
        version = env!("CARGO_PKG_VERSION")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dashboard_html_contains_expected_endpoints_and_structure() {
        assert!(DASHBOARD_HTML.contains("<!DOCTYPE html>"));
        assert!(DASHBOARD_HTML.contains("/api/status"));
        assert!(DASHBOARD_HTML.contains("/api/skills"));
        assert!(DASHBOARD_HTML.contains("/api/metrics"));
        assert!(DASHBOARD_HTML.contains("/healthz"));
        assert!(DASHBOARD_HTML.contains("<style>"));
        assert!(DASHBOARD_HTML.contains("<script>"));
    }

    #[test]
    fn generate_html_report_renders_kpis_and_top_tools() {
        let html = generate_html_report(
            "Conduit Weekly Report",
            1250,
            4_500_000,
            13.50,
            &[
                ("github__search_code".to_string(), 800, 8.40),
                ("postgres__query".to_string(), 450, 5.10),
            ],
        );

        assert!(html.contains("<!DOCTYPE html>"));
        assert!(html.contains("<title>Conduit Weekly Report</title>"));
        assert!(html.contains("<h1>Conduit Weekly Report</h1>"));
        assert!(html.contains("1250"));
        assert!(html.contains("4500000"));
        assert!(html.contains("$13.50"));
        assert!(html.contains("github__search_code"));
        assert!(html.contains("$8.40"));
        assert!(html.contains("postgres__query"));
    }

    #[test]
    fn generate_html_report_escapes_html_entities_safely() {
        let html = generate_html_report(
            r#"Report <script>alert("xss")</script> & 'quotes'"#,
            10,
            1000,
            0.25,
            &[(
                r#"evil__<img src=x onerror="alert(1)">"#.to_string(),
                5,
                0.15,
            )],
        );

        assert!(!html.contains("<script>alert"));
        assert!(!html.contains("<img src=x"));
        assert!(html.contains("&lt;script&gt;alert(&quot;xss&quot;)&lt;/script&gt;"));
        assert!(html.contains("&amp; &#x27;quotes&#x27;"));
        assert!(html.contains("evil__&lt;img src=x onerror=&quot;alert(1)&quot;&gt;"));
    }

    #[test]
    fn generate_html_report_handles_empty_tools_and_non_finite_usd() {
        let html = generate_html_report("Empty Report", 0, 0, f64::NAN, &[]);
        assert!(html.contains("No tool invocations recorded."));
        assert!(html.contains("$0.00"));
    }
}
