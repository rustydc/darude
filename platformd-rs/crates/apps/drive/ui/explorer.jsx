import React, { useMemo, useRef } from "react";
import { Filemanager, Willow } from "@svar-ui/react-filemanager";
import { basename, ext, fileURL } from "./api.js";
import { isImage } from "./preview.jsx";

// Use local icons instead of SVAR's default network icon provider.
export function icon(item) {
  const folder = item.kind === "dir",
    image = isImage(item.path);
  const color = folder
    ? "#e8ad42"
    : image
      ? "#8a74d9"
      : { pdf: "#da6354", csv: "#309672", xlsx: "#309672", mp4: "#ae59a1", md: "#547dd0" }[
          ext(item.path)
        ] || "#6488be";
  const mark = folder
    ? '<path fill="#d29934" d="M2 8q0-3 3-3h8l4 4h10q3 0 3 3v12H2z"/><path fill="' +
      color +
      '" d="M2 12h28v12q0 3-3 3H5q-3 0-3-3z"/>'
    : '<path fill="' +
      color +
      '" d="M6 5q0-3 3-3h10l7 7v18q0 3-3 3H9q-3 0-3-3z"/><path fill="#fff" opacity=".55" d="M19 2v7h7z"/>' +
      (image
        ? '<path fill="white" d="M9 23l4-6 3 4 3-6 4 8z"/>'
        : '<path stroke="white" stroke-width="2" d="M11 15h10m-10 4h10m-10 4h6"/>');
  return (
    "data:image/svg+xml," +
    encodeURIComponent('<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32">' + mark + "</svg>")
  );
}

// One folder is loaded at a time. SVAR handles sorting, multi-select, keyboard
// navigation and both layouts. All changes go through the grant-checked API.
export function Explorer({ files, mode, select, open }) {
  const live = useRef();
  live.current = { select, open };
  const data = useMemo(
    () =>
      files.map((item, index) => ({
        id: "/" + basename(item.path),
        type: item.kind === "dir" ? "folder" : "file",
        index,
        size: item.kind === "dir" ? undefined : item.size,
        date: new Date(item.modified),
      })),
    [files],
  );
  return (
    <div className="explorer">
      <Willow fonts={false}>
        <Filemanager
          data={data}
          mode={mode}
          readonly
          menuOptions={() => []}
          icons={(row) => (files[row.index] ? icon(files[row.index]) : false)}
          previews={(row) => {
            const item = files[row.index];
            return item?.kind === "file" && isImage(item.path) && item.size < 4 * 1024 * 1024
              ? fileURL(item, true)
              : null;
          }}
          init={(api) => {
            const entry = (id) => files[api.getFile(id)?.index];
            function enter({ id }) {
              const file = entry(id);
              if (file) live.current.open(file);
              return false;
            }
            api.intercept("open-file", enter);
            api.intercept("set-path", enter);
            api.on("select-file", () => {
              const ids = api.getState().panels[0].selected;
              live.current.select(ids.map(entry).filter(Boolean));
            });
          }}
        />
      </Willow>
    </div>
  );
}
