import { build } from "esbuild";
import { readFileSync, writeFileSync } from "node:fs";

await build({
  entryPoints: ["projects.jsx"],
  bundle: true,
  target: "es2022",
  minify: true,
  outfile: "../assets/projects.js",
  external: ["./inter.woff2"],
  legalComments: "inline",
});
const licenses = ["lucide-react", "react", "react-dom", "scheduler"].map(
  (name) => name + "\n" + readFileSync("node_modules/" + name + "/LICENSE", "utf8"),
);
writeFileSync("../assets/licenses.txt", licenses.join("\n").replace(/[ \t]+$/gm, ""));
