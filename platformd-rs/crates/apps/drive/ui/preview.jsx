import React, { useState, useRef, useEffect } from "react";
import {
  ChevronLeft,
  ChevronRight,
  Download,
  Search,
  ZoomIn,
  ZoomOut,
  RotateCw,
  Maximize,
  MoveHorizontal,
  X,
  File,
  ChevronUp,
  ChevronDown,
} from "lucide-react";
import { fileURL, basename, checked, ext } from "./api.js";

export function Icon({ label, children, ...rest }) {
  return (
    <button type="button" className="icon" aria-label={label} title={label} {...rest}>
      {children}
    </button>
  );
}

function Reader({ url }) {
  const container = useRef(null),
    controls = useRef(null);
  const [state, set] = useState({ page: 1, total: 0 }),
    [query, search] = useState(""),
    [show, toggle] = useState(false);
  useEffect(() => {
    let disposed = false;
    const css = document.createElement("link");
    css.rel = "stylesheet";
    css.href = "./reader.css";
    const styleReady = new Promise((resolve, reject) => {
      css.onload = resolve;
      css.onerror = reject;
    });
    document.head.append(css);
    Promise.all([import("./reader.mjs"), styleReady])
      .then(([mod]) => {
        if (!disposed)
          controls.current = mod.attach(container.current, url, (next) =>
            set((old) => ({ ...old, ...next })),
          );
      })
      .catch(() => set({ error: "Unable to load the PDF viewer." }));
    const findKey = (e) => {
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "f" && controls.current) {
        e.preventDefault();
        toggle(true);
        document.querySelector(".findBar input")?.select();
      }
    };
    document.addEventListener("keydown", findKey);
    return () => {
      document.removeEventListener("keydown", findKey);
      disposed = true;
      controls.current?.destroy();
      css.remove();
    };
  }, [url]);
  const { page, total, scale, error, matches } = state;
  return (
    <div className="reader">
      {total > 0 && (
        <div className="pdfControls">
          <Icon
            label="Previous page"
            disabled={page === 1}
            onClick={() => controls.current.go(page - 1)}
          >
            <ChevronLeft />
          </Icon>
          <form
            onSubmit={(e) => {
              e.preventDefault();
              controls.current.go(+e.currentTarget.page.value);
            }}
          >
            <input
              aria-label="Page"
              name="page"
              type="number"
              key={page}
              defaultValue={page}
              min="1"
              max={total}
            />
            <span> / {total}</span>
          </form>
          <Icon
            label="Next page"
            disabled={page === total}
            onClick={() => controls.current.go(page + 1)}
          >
            <ChevronRight />
          </Icon>
          <i />
          <Icon label="Zoom out" onClick={() => controls.current.zoom(-1)}>
            <ZoomOut />
          </Icon>
          <span className="scale">{scale}%</span>
          <Icon label="Zoom in" onClick={() => controls.current.zoom(1)}>
            <ZoomIn />
          </Icon>
          <Icon label="Fit page" onClick={() => controls.current.fit("page-fit")}>
            <Maximize />
          </Icon>
          <Icon label="Fit width" onClick={() => controls.current.fit()}>
            <MoveHorizontal />
          </Icon>
          <i />
          <Icon label="Rotate clockwise" onClick={() => controls.current.rotate()}>
            <RotateCw />
          </Icon>
          <Icon
            label="Find in PDF"
            aria-pressed={show}
            onClick={() => {
              toggle(!show);
              search("");
              controls.current.find("");
            }}
          >
            <Search />
          </Icon>
        </div>
      )}
      {show && (
        <div className="pdfControls findBar">
          <input
            autoFocus
            type="search"
            placeholder="Find in PDF"
            aria-label="Find text"
            value={query}
            onChange={(e) => {
              search(e.target.value);
              controls.current.find(e.target.value);
            }}
            onKeyDown={(e) => {
              if (e.key === "Enter") controls.current.find(query, true, e.shiftKey);
            }}
          />
          {query && matches && (
            <span>
              {matches.current} of {matches.total}
            </span>
          )}
          <Icon label="Previous match" onClick={() => controls.current.find(query, true, true)}>
            <ChevronUp />
          </Icon>
          <Icon label="Next match" onClick={() => controls.current.find(query, true)}>
            <ChevronDown />
          </Icon>
        </div>
      )}
      {(!total || error) && <p role="status">{error || "Opening PDF…"}</p>}
      <div className="sheets">
        <div className="pdfScroll" ref={container} tabIndex={0}>
          <div className="pdfViewer" />
        </div>
      </div>
    </div>
  );
}

function Text({ url }) {
  const [text, set] = useState("Loading…");
  useEffect(() => {
    const signal = new AbortController();
    fetch(url, { signal: signal.signal, headers: { Range: "bytes=0-524287" } })
      .then(async (r) => {
        if (r.status === 416) return "";
        await checked(r);
        const size = Number(r.headers.get("content-range")?.split("/")[1]);
        return (
          (await r.text()) +
          (size > 524288 ? "\n\nPreview limited to 512 KB. Download to read the whole file." : "")
        );
      })
      .then(set)
      .catch(() => set("Unable to preview this document."));
    return () => signal.abort();
  }, [url]);
  return <pre>{text}</pre>;
}

export const isImage = (name) => ["png", "webp", "avif", "jpg", "jpeg", "gif"].includes(ext(name));
export function Preview({ item, close }) {
  const name = basename(item.path),
    type = ext(name),
    url = fileURL(item, true);
  let content;
  if (type === "pdf") content = <Reader url={url} />;
  else if (isImage(name)) content = <img src={url} alt={name} />;
  else if (["mp4", "webm", "m4v"].includes(type)) content = <video controls playsInline src={url} />;
  else if (["mp3", "ogg", "wav", "m4a"].includes(type)) content = <audio controls src={url} />;
  else if (
    [
      "txt",
      "md",
      "csv",
      "log",
      "json",
      "html",
      "css",
      "xml",
      "svg",
      "js",
      "py",
      "rs",
      "toml",
      "yaml",
      "yml",
    ].includes(type)
  )
    content = <Text url={url} />;
  else
    content = (
      <div className="empty">
        <File />
        <h3>No preview available</h3>
        <a className="solid" href={fileURL(item)} download={name}>
          Download file
        </a>
      </div>
    );
  return (
    <section className="preview" aria-label="File preview">
      <header>
        <Icon label="Close preview" onClick={close}>
          <X />
        </Icon>
        <strong>{name}</strong>
        <a className="soft" href={fileURL(item)} download={name}>
          <Download />
          Download
        </a>
      </header>
      <div className="media">{content}</div>
    </section>
  );
}
