import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const diagnosticsJson = /(<script type="application\/json" id="diagnostics_json">)([\s\S]*?)(<\/script>)/;

export const standaloneDiagnosticsKeys = JSON.parse(
    readFileSync(new URL("./expected/admin-diagnostics-keys.json", import.meta.url), "utf8"),
);

export function adminDiagnostics(html) {
    const match = diagnosticsJson.exec(html);
    assert.ok(match, "the diagnostics page embeds its JSON");
    return JSON.parse(match[2]);
}

export function normalizeAdminDiagnostics(html) {
    // The callers check the JSON keys separately. Keep the tags and all other markup.
    return html.replace(diagnosticsJson, "$1<runtime JSON>$3")
        .replace(/(<span id="(?:server-installed|dns-resolved|ntp-server-string|time-server-string)">)[^<]*(<\/span>)/g, "$1<runtime value>$2")
        .replace(/(<span><b>SQLite:<\/b> )[^<]+(<\/span>)/, "$1<database version>$2")
        .replace(/(<span class="d-block"><b>)[\w-]+ \/ [\w-]+(<\/b><\/span>)/, "$1<host platform>$2")
        .replace(/(Running within a container<\/dt>\s*<dd class="col-sm-7">)\s*<span class="d-block"><b>[^<]+<\/b><\/span>\s*(<\/dd>)/,
            "$1<container status>$2")
        .replace(/(<span><b>Server:<\/b> )\d{4}-\d\d-\d\d [^<]+(<\/span>)/, "$1<local time>$2");
}
