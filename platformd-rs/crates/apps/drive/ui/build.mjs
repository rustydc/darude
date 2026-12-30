// Check the bundles in so first-party builds stay Rust-only and grains need no egress.
import { build } from "esbuild";
import { copyFileSync, readFileSync, writeFileSync } from "node:fs";
const read = (file) => readFileSync(file, "utf8");
const options = {
  bundle: true,
  minify: true,
  legalComments: "inline",
  target: "es2022",
  format: "esm",
  loader: { ".svg": "dataurl", ".gif": "dataurl", ".png": "dataurl" },
};
await build({
  ...options,
  entryPoints: ["drive.jsx"],
  outfile: "../assets/drive.js",
  external: ["./reader.mjs", "./inter.woff2"],
  plugins: [
    {
      name: "local-fonts",
      setup(build) {
        build.onLoad({ filter: /dist-full\/index\.css$/ }, ({ path }) => ({
          contents: read(path).replace(/@font-face\s*\{[^}]+\}/g, ""),
          loader: "css",
        }));
      },
    },
  ],
});
await build({ ...options, entryPoints: ["pdf.js"], outfile: "../assets/reader.mjs" });
copyFileSync("node_modules/pdfjs-dist/build/pdf.worker.min.mjs", "../assets/pdf.worker.mjs");
for (const file of ["jbig2.wasm", "openjpeg.wasm", "qcms_bg.wasm"])
  copyFileSync("node_modules/pdfjs-dist/wasm/" + file, "../assets/" + file);
const licenses = [
  ...["JBIG2", "OPENJPEG", "QCMS", "PDFJS_JBIG2", "PDFJS_OPENJPEG", "PDFJS_QCMS"].map(
    (name) => "pdfjs-dist/wasm/LICENSE_" + name,
  ),
  "@svar-ui/react-filemanager/license.txt",
  "react/LICENSE",
  "react-dom/LICENSE",
  "scheduler/LICENSE",
  "lucide-react/LICENSE",
  "pdfjs-dist/LICENSE",
];
writeFileSync(
  "../assets/licenses.txt",
  licenses
    .map((file) => file + "\n" + read("node_modules/" + file).replace(/[ \t]+$/gm, ""))
    .join("\n") +
    "\n" +
    read("../../whiteboard/assets/Inter-LICENSE.txt"),
);
