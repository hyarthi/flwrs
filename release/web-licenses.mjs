// Licence notices for the web UI's production npm packages (the ones its
// bundle embeds): node web-licenses.mjs <app/web> > notices.txt
import { execFileSync } from "node:child_process";
import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";

const web = process.argv[2];
const tree = JSON.parse(
  execFileSync("npm", ["ls", "--omit=dev", "--all", "--json", "--long"], {
    cwd: web,
    encoding: "utf8",
    maxBuffer: 64 * 1024 * 1024,
  }),
);
const seen = new Map();
(function walk(deps) {
  for (const [name, dep] of Object.entries(deps ?? {})) {
    const key = `${name}@${dep.version}`;
    if (dep.path && !seen.has(key)) {
      seen.set(key, dep);
      walk(dep.dependencies);
    }
  }
})(tree.dependencies);

const out = ["Third-party licences: the web UI's npm packages", ""];
for (const [key, dep] of [...seen].sort(([a], [b]) => a.localeCompare(b))) {
  const pkg = JSON.parse(readFileSync(join(dep.path, "package.json"), "utf8"));
  const license = typeof pkg.license === "string" ? pkg.license : JSON.stringify(pkg.license ?? "UNKNOWN");
  const file = readdirSync(dep.path).find((f) => /^(licen[cs]e|copying)/i.test(f));
  out.push("=".repeat(72), `${key}: ${license}`, "");
  out.push(file ? readFileSync(join(dep.path, file), "utf8").trim() : "(no licence file in the package)", "");
}
process.stdout.write(out.join("\n") + "\n");
