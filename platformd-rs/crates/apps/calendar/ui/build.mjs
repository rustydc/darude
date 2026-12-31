import { tzlib_get_ical_block, tzlib_get_timezones } from "timezones-ical-library";
import { build } from "esbuild";
import { readFileSync, writeFileSync } from "node:fs";

await build({
  entryPoints: ["calendar.jsx"],
  bundle: true,
  target: "es2022",
  minify: true,
  outfile: "../assets/calendar.js",
  external: ["./inter.woff2"],
  legalComments: "inline",
});
const licenses = [
  "lucide-react",
  "react",
  "react-dom",
  "scheduler",
  "preact",
  "timezones-ical-library",
].map((name) => name + "\n" + readFileSync("node_modules/" + name + "/LICENSE", "utf8"));
for (const plugin of ["core", "daygrid", "timegrid", "interaction", "list", "react"]) {
  const name = "@fullcalendar/" + plugin;
  licenses.push(
    name +
      "\n" +
      readFileSync("node_modules/" + name + "/LICENSE." + (plugin === "react" ? "txt" : "md"), "utf8"),
  );
}
writeFileSync("../assets/licenses.txt", licenses.join("\n").replace(/[ \t]+$/gm, ""));

// Embed zone components for offline export to clients without an IANA
// database. Aliases must use the exact same TZID as the event.
const zones = {};
for (const id of tzlib_get_timezones()) {
  const [component] = tzlib_get_ical_block(id);
  if (component?.startsWith("BEGIN:VTIMEZONE"))
    zones[id] = component.replace(/\r/g, "").replace(/^TZID:.*$/m, "TZID:" + id);
}
writeFileSync("../assets/timezones.json", JSON.stringify(zones, null, 2) + "\n");
