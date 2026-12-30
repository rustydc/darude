import "@svar-ui/react-filemanager/all.css";
import React, { useState, useEffect, useRef } from "react";
import { createRoot } from "react-dom/client";
import {
  House,
  Star,
  Clock3,
  ChevronRight,
  Search,
  RefreshCw,
  Menu,
  FolderPlus,
  Upload,
  FolderUp,
  LayoutGrid,
  List,
  HardDrive,
  LockKeyhole,
  Plus,
  X,
  Download,
  Pencil,
  Trash2,
  Copy,
  FolderInput,
  ArrowUpRight,
  UsersRound,
  ArrowLeft,
  FolderOpen,
  Info,
} from "lucide-react";
import {
  get,
  change,
  listing,
  bytes,
  basename,
  join,
  parent,
  fileURL,
  key,
  upload,
  copy,
} from "./api.js";
import { Icon, Preview } from "./preview.jsx";
import { Explorer, icon } from "./explorer.jsx";
import "./style.css";

const HOME = { page: "Home" };
const sections = [
  ["Home", House],
  ["Recent", Clock3],
  ["Starred", Star],
];
const same = (a, b) => key(a) === key(b);
const label = (v) => v.name + (v.duplicate ? " · " + v.id.slice(0, 5) : "");

function Modal({ children, close }) {
  const ref = useRef();
  useEffect(() => {
    const dialog = ref.current;
    dialog.showModal();
    return () => dialog.close();
  }, []);
  return (
    <dialog
      ref={ref}
      onCancel={close}
      onClick={(e) => {
        if (e.target === ref.currentTarget) close();
      }}
    >
      {children}
    </dialog>
  );
}

function VolumeCard({ volume: v, open }) {
  const [usage, set] = useState();
  useEffect(() => {
    get("usage", { id: v.id })
      .then(set)
      .catch(() => {});
  }, [v.id]);
  return (
    <button className="volumeCard" onClick={open}>
      <span className="volArt">
        <HardDrive />
      </span>
      <span className="volText">
        <b>{label(v)}</b>
        <small>
          {usage
            ? bytes(usage.used) + (usage.limit ? " of " + bytes(usage.limit) : "") + " used"
            : "Volume"}
        </small>
      </span>
      <span className="access">
        {v.write ? <Pencil /> : <LockKeyhole />}
        {v.write ? "Can edit" : "View only"}
      </span>
      <ChevronRight className="forward" />
    </button>
  );
}

function Destination({ volumes, source, mode, submit, close }) {
  const [dir, set] = useState({ id: volumes[0].id, path: "" }),
    [folders, show] = useState([]),
    [error, fail] = useState("");
  useEffect(() => {
    let active = true;
    show([]);
    fail("");
    listing(dir.id, dir.path)
      .then((files) => {
        if (active)
          show(
            files.filter(
              (f) => f.kind === "dir" && !(mode === "Move" && source.some((s) => same(f, s))),
            ),
          );
      })
      .catch((e) => {
        if (active) fail(e.message);
      });
    return () => {
      active = false;
    };
  }, [dir]);
  return (
    <section className="modal">
      <h2>{mode} to</h2>
      <select
        aria-label="Destination volume"
        value={dir.id}
        onChange={(e) => set({ id: e.target.value, path: "" })}
      >
        {volumes.map((v) => (
          <option key={v.id} value={v.id}>
            {label(v)}
          </option>
        ))}
      </select>
      <div className="places">
        {dir.path && (
          <button onClick={() => set({ ...dir, path: parent(dir.path) })}>
            <ArrowLeft />
            {dir.path}
          </button>
        )}
        {folders.map((f) => (
          <button key={f.path} onClick={() => set(f)}>
            <FolderOpen />
            {f.name}
            <ChevronRight />
          </button>
        ))}
        {!folders.length && <p>{error || "No subfolders"}</p>}
      </div>
      <footer>
        <button onClick={close}>Cancel</button>
        <button className="solid" disabled={!!error} onClick={() => submit(dir)}>
          {mode} here
        </button>
      </footer>
    </section>
  );
}

function Drive() {
  const [session, setSession] = useState(),
    [page, navigate] = useState(HOME),
    [mode, setMode] = useState(innerWidth < 600 ? "cards" : "table");
  const [data, setData] = useState(null),
    [selected, select] = useState([]),
    [query, setQuery] = useState("");
  const [notice, tell] = useState(""),
    [busy, report] = useState(""),
    [drag, setDrag] = useState(false);
  const [drawer, toggle] = useState(false),
    [dialog, ask] = useState(null),
    [preview, previewFile] = useState(null);
  const [history, remember] = useState({ Starred: [], Recent: [] });
  const input = useRef(),
    folder = useRef(),
    searchBox = useRef(),
    generation = useRef(0);
  const volumes = session?.volumes || [],
    volume = volumes.find((v) => v.id === page.id);
  const savedKey = (user) => "drive:v1:" + location.pathname + ":" + user;
  const first = selected[0],
    single = selected.length === 1;
  const current = useRef(page);
  current.current = page;
  const dirs = page.path?.split("/").filter(Boolean) || [];
  const writable = volumes.filter((v) => v.write);
  const starred = (item) => history.Starred.some((s) => same(s, item));
  const close = () => ask(null);
  const clear = () => {
    select([]);
    setData((d) => (d ? { ...d, version: d.version + 1 } : null));
  };

  function save(next) {
    remember(next);
    try {
      localStorage.setItem(savedKey(session.user), JSON.stringify(next));
    } catch {
      tell("Personal shortcuts are only available for this session.");
    }
  }

  function star(item) {
    const list = history.Starred.filter((i) => !same(i, item));
    if (!starred(item)) list.unshift(item);
    save({ ...history, Starred: list });
    if (page.page === "Starred") setData({ ...data, files: data.files.filter((i) => !same(i, item)) });
  }

  function open(item) {
    if (item.kind === "dir") return go({ id: item.id, path: item.path });
    if (item.kind !== "file") return tell("Links can’t be previewed.");
    save({ ...history, Recent: [item, ...history.Recent.filter((i) => !same(i, item))].slice(0, 40) });
    previewFile(item);
  }

  function relocate(shortcuts, item, to) {
    const next = {};
    for (const list of ["Starred", "Recent"]) {
      next[list] = shortcuts[list].flatMap((saved) => {
        if (saved.id !== item.id || !(same(item, saved) || saved.path.startsWith(item.path + "/")))
          return [saved];
        if (!to) return [];
        return [{ ...saved, path: to + saved.path.slice(item.path.length) }];
      });
    }
    save(next);
    return next;
  }

  function go(next) {
    generation.current++;
    setQuery(next.query || "");
    toggle(false);
    close();
    select([]);
    setData(null);
    tell("");
    navigate({ ...next });
  }

  async function refresh(destination = page) {
    const version = ++generation.current;
    try {
      const session = await get("volumes");
      if (version !== generation.current) return;
      const roots = session.volumes;
      for (const v of roots) v.duplicate = roots.some((o) => o.id !== v.id && o.name === v.name);
      setSession(session);
      const present = (item) => roots.some((v) => v.id === item.id);
      const shortcuts = { Recent: [], Starred: [] };
      try {
        const saved = JSON.parse(localStorage.getItem(savedKey(session.user)));
        for (const k in shortcuts) shortcuts[k] = saved?.[k]?.filter(present) || [];
      } catch {}
      remember(shortcuts);
      if (destination.id && !present(destination)) {
        go(HOME);
        return;
      }
      let files = [],
        limited = false;
      if (destination.id) files = await listing(destination.id, destination.path);
      else if (destination.query) {
        const groups = await Promise.all(
          roots.map(async ({ id }) => {
            const { paths, truncated } = await get("search", { id, query: destination.query });
            if (truncated) limited = true;
            return paths.map((path) => ({ id, path, kind: "file" }));
          }),
        );
        files = groups.flat();
      } else if (destination.page === "Home") {
        const groups = await Promise.all(
          roots.map(async ({ id }) => {
            const { entries, next } = await get("list", { id });
            if (next) limited = true;
            return entries.filter((i) => i.kind === "file").map((i) => ({ ...i, id, path: i.name }));
          }),
        );
        files = groups
          .flat()
          .sort((a, b) => b.modified - a.modified)
          .slice(0, 10);
      } else {
        const refs = shortcuts[destination.page];
        files = (
          await Promise.all(
            refs.map(async ({ id, path }) => {
              try {
                return { ...(await get("stat", { id, path })), id, path };
              } catch {
                return null;
              }
            }),
          )
        ).filter(Boolean);
      }
      if (version === generation.current) {
        select([]);
        setData({ files, limited, version });
      }
    } catch (e) {
      if (version === generation.current) {
        setData(null);
        tell(e.message);
      }
    }
  }

  useEffect(() => {
    refresh(page);
  }, [page]);
  useEffect(() => {
    const keys = (e) => {
      if (!dialog && !preview && e.key === "/" && e.target.tagName !== "INPUT") {
        e.preventDefault();
        searchBox.current.focus();
      }
      if (!dialog && !preview && e.key === "Escape") {
        toggle(false);
        clear();
      }
    };
    document.addEventListener("keydown", keys);
    return () => document.removeEventListener("keydown", keys);
  });

  const progress = (name, offset, size) =>
    report(name + " · " + (size ? Math.round((100 * offset) / size) : 0) + "%");
  async function run(task, success) {
    if (busy) return;
    close();
    tell("");
    report("Working…");
    try {
      await task();
      tell(success);
    } catch (e) {
      tell(e.message);
    } finally {
      report("");
      await refresh(current.current);
    }
  }

  function send(items) {
    const files = Array.from(items);
    if (!volume?.write || !files.length) return;
    run(
      async () => {
        for (const f of files)
          await upload(volume.id, join(page.path, f.webkitRelativePath || f.name), f, progress);
      },
      files.length === 1 ? "File uploaded" : files.length + " files uploaded",
    );
  }

  function mutate(target) {
    const op = dialog;
    run(async () => {
      const name = typeof target === "string" ? target.trim() : "";
      if (
        ["New folder", "Rename"].includes(op) &&
        (!name || name.includes("/") || [".", ".."].includes(name))
      )
        throw Error("Enter a valid name without slashes.");
      if (op === "New folder") return change("mkdir", { id: page.id, path: join(page.path, name) });
      let updated = history;
      for (const item of selected) {
        if (op === "Rename" || op === "Move") {
          const to = op === "Rename" ? join(page.path, name) : join(target.path, basename(item.path));
          if (to !== item.path) {
            await change("rename", item, { to });
            updated = relocate(updated, item, to);
          }
        }
        if (op === "Delete") {
          await change("remove", item, { recursive: item.kind === "dir" ? 1 : 0 });
          updated = relocate(updated, item, null);
        }

        if (op === "Copy") await copy(item, target.id, target.path, progress);
      }
    }, { "New folder": "Folder created", Delete: "Deleted", Rename: "Renamed", Move: "Moved", Copy: "Copied" }[op]);
  }

  const help = (
    <section className="modal">
      <h2>Connect a volume</h2>
      <p>
        In Darude’s sidebar, open a volume and choose this grain under <b>Share with a grain</b>. Leave
        the mount slot blank, then choose Share.
      </p>
      <p>
        Everyone who can open this Drive can read all its volumes. Select <b>Can write</b> only if Drive
        editors should be able to change and delete these files.
      </p>
      <footer>
        <button
          className="solid"
          onClick={() => {
            close();
            go(HOME);
          }}
        >
          <RefreshCw />
          Refresh volumes
        </button>
      </footer>
    </section>
  );

  return (
    <div className={"drive" + (drawer ? " drawerOpen" : "")}>
      {drawer && <button aria-label="Close sidebar" className="scrim" onClick={() => toggle(false)} />}
      <aside>
        <button className="brand" onClick={() => go(HOME)}>
          <img src="./icon.svg" alt="" />
          Shared Drive
        </button>
        <nav>
          {sections.map(([name, I]) => (
            <button key={name} aria-current={page.page === name} onClick={() => go({ page: name })}>
              <I />
              {name}
            </button>
          ))}
          <h4>
            Volumes{" "}
            <Icon label="Connect volume" onClick={() => ask("help")}>
              <Plus />
            </Icon>
          </h4>
          {volumes.map((v) => (
            <button
              key={v.id}
              aria-current={page.id === v.id}
              onClick={() => go({ id: v.id, path: "" })}
            >
              <HardDrive />
              <span>{label(v)}</span>
              {!v.write && <LockKeyhole className="tiny" />}
            </button>
          ))}
        </nav>
        <button className="about" onClick={() => ask("help")}>
          <UsersRound />
          Sharing & access
        </button>
      </aside>
      <main
        onDragOver={(e) => {
          if (e.dataTransfer.types.includes("Files")) {
            e.preventDefault();
            setDrag(!!volume?.write);
          }
        }}
        onDragLeave={(e) => {
          if (!e.currentTarget.contains(e.relatedTarget)) setDrag(false);
        }}
        onDropCapture={(e) => {
          e.preventDefault();
          e.stopPropagation();
          setDrag(false);
          send(e.dataTransfer.files);
        }}
      >
        <header className="top">
          <Icon label="Open sidebar" onClick={() => toggle(true)}>
            <Menu />
          </Icon>
          <form
            className="search"
            onSubmit={(e) => {
              e.preventDefault();
              if (query.trim()) go({ query: query.trim() });
            }}
          >
            <Search />
            <input
              ref={searchBox}
              placeholder="Search all volumes"
              aria-label="Search all volumes"
              value={query}
              onChange={(e) => setQuery(e.target.value)}
            />
            {query ? (
              <Icon
                label="Clear search"
                onClick={() => {
                  setQuery("");
                  if (page.query) go(HOME);
                }}
              >
                <X />
              </Icon>
            ) : (
              <kbd>/</kbd>
            )}
          </form>
          <Icon label="Refresh" onClick={() => go(page)}>
            <RefreshCw />
          </Icon>
          {session && (
            <span className="role">
              {session.edit ? <Pencil /> : <LockKeyhole />}
              {session.edit ? "Editor" : "Viewer"}
            </span>
          )}
        </header>
        <div className="work">
          {volume ? (
            <div className="title">
              <div className="crumbs">
                <Icon
                  label="Go up"
                  onClick={() => go(page.path ? { ...page, path: parent(page.path) } : HOME)}
                >
                  <ArrowLeft />
                </Icon>
                {[label(volume), ...dirs].map((part, i) => (
                  <React.Fragment key={i}>
                    {i > 0 && <ChevronRight />}
                    <button onClick={() => go({ id: page.id, path: dirs.slice(0, i).join("/") })}>
                      {part}
                    </button>
                  </React.Fragment>
                ))}
              </div>
              {!volume.write ? (
                <span className="access">
                  <LockKeyhole />
                  View only
                </span>
              ) : (
                <div className="create">
                  <Icon label="New folder" disabled={!!busy} onClick={() => ask("New folder")}>
                    <FolderPlus />
                  </Icon>
                  <Icon label="Upload folder" disabled={!!busy} onClick={() => folder.current.click()}>
                    <FolderUp />
                  </Icon>
                  <button className="solid" disabled={!!busy} onClick={() => input.current.click()}>
                    <Upload />
                    Upload
                  </button>
                </div>
              )}
            </div>
          ) : (
            <h1>{page.query ? "Results for “" + page.query + "”" : page.page}</h1>
          )}
          {busy && (
            <p className="progress" role="status">
              {busy}
            </p>
          )}
          {notice && (
            <div className="notice" role="status">
              <Info />
              {notice}
              <Icon label="Dismiss" onClick={() => tell("")}>
                <X />
              </Icon>
            </div>
          )}
          {!data && !notice && <p>Loading…</p>}
          {data && !volume && (
            <div className="scroll">
              {page.page === "Home" && (
                <>
                  <div className="sub">
                    <h2>Volumes</h2>
                    <button onClick={() => ask("help")}>
                      <Plus />
                      Connect volume
                    </button>
                  </div>
                  <div className="volumeGrid">
                    {volumes.map((v) => (
                      <VolumeCard key={v.id} volume={v} open={() => go({ id: v.id, path: "" })} />
                    ))}
                  </div>
                  {!volumes.length ? help : <h2>Top-level files</h2>}
                </>
              )}
              {data.files.map((item) => {
                const v = volumes.find((v) => item.id === v.id);
                return (
                  <div key={key(item)} className="shortcut">
                    <button onClick={() => open(item)}>
                      <img src={icon(item)} alt="" />
                      <b>{basename(item.path)}</b>
                    </button>
                    <button
                      title="Open containing folder"
                      onClick={() => go({ id: v.id, path: parent(item.path) })}
                    >
                      <span>{parent(item.path) ? join(label(v), parent(item.path)) : label(v)}</span>
                      <ArrowUpRight />
                    </button>
                    <small>{item.kind === "file" && item.size != null ? bytes(item.size) : ""}</small>
                    <Icon
                      label={starred(item) ? "Unstar" : "Star"}
                      aria-pressed={starred(item)}
                      onClick={() => star(item)}
                    >
                      <Star />
                    </Icon>
                  </div>
                );
              })}
              {data.limited && (
                <p>Showing a limited set of files. Open a volume to browse the full list.</p>
              )}
              {!data.files.length && !!volumes.length && (
                <div className="empty">
                  <FolderOpen />
                  <h3>
                    {page.query
                      ? "No matching files"
                      : page.page === "Starred"
                        ? "Star a file or folder for quick access"
                        : page.page === "Recent"
                          ? "Files you open will appear here"
                          : "Open a volume to browse folders"}
                  </h3>
                </div>
              )}
            </div>
          )}
          {volume && data && (
            <>
              <div className="actions">
                {!first ? (
                  <small>
                    {data.files.length} {data.files.length === 1 ? "item" : "items"}
                  </small>
                ) : (
                  <>
                    <Icon label="Clear selection" onClick={clear}>
                      <X />
                    </Icon>
                    {single ? (
                      <button onClick={() => open(first)}>Open</button>
                    ) : (
                      <small>{selected.length} selected</small>
                    )}
                    {single && (
                      <Icon
                        label={starred(first) ? "Unstar" : "Star"}
                        aria-pressed={starred(first)}
                        onClick={() => star(first)}
                      >
                        <Star />
                      </Icon>
                    )}
                    {single && first.kind === "file" && (
                      <a
                        href={fileURL(first)}
                        download={basename(first.path)}
                        className="icon"
                        title="Download"
                        aria-label="Download"
                      >
                        <Download />
                      </a>
                    )}
                    {writable.length > 0 && selected.every((s) => s.kind === "file") && (
                      <Icon label="Copy" onClick={() => ask("Copy")}>
                        <Copy />
                      </Icon>
                    )}
                    {volume.write && (
                      <>
                        {single && (
                          <Icon label="Rename" onClick={() => ask("Rename")}>
                            <Pencil />
                          </Icon>
                        )}
                        <Icon label="Move" onClick={() => ask("Move")}>
                          <FolderInput />
                        </Icon>
                        <Icon label="Delete" onClick={() => ask("Delete")}>
                          <Trash2 />
                        </Icon>
                      </>
                    )}
                  </>
                )}
                <div className="switcher">
                  <Icon
                    label="List view"
                    aria-pressed={mode === "table"}
                    onClick={() => {
                      clear();
                      setMode("table");
                    }}
                  >
                    <List />
                  </Icon>
                  <Icon
                    label="Grid view"
                    aria-pressed={mode === "cards"}
                    onClick={() => {
                      clear();
                      setMode("cards");
                    }}
                  >
                    <LayoutGrid />
                  </Icon>
                </div>
              </div>
              {data.files.length ? (
                <Explorer
                  key={data.version}
                  files={data.files}
                  mode={mode}
                  select={select}
                  open={open}
                />
              ) : (
                <div className="empty">
                  <FolderOpen />
                  <h3>This folder is empty</h3>
                  {volume.write && (
                    <button className="soft" onClick={() => input.current.click()}>
                      Choose files or drop them here
                    </button>
                  )}
                </div>
              )}
            </>
          )}
        </div>
        {drag && (
          <div className="drop">
            <Upload />
            Drop files to upload
          </div>
        )}
        <input
          type="file"
          multiple
          hidden
          ref={input}
          aria-label="Choose files"
          onChange={(e) => {
            send(e.target.files);
            e.target.value = "";
          }}
        />
        <input
          type="file"
          multiple
          hidden
          webkitdirectory=""
          ref={folder}
          aria-label="Choose folder"
          onChange={(e) => {
            send(e.target.files);
            e.target.value = "";
          }}
        />
      </main>
      {preview && (
        <Modal close={() => previewFile(null)}>
          <Preview item={preview} close={() => previewFile(null)} />
        </Modal>
      )}
      {dialog && (
        <Modal close={close}>
          {dialog === "help" ? (
            help
          ) : ["Move", "Copy"].includes(dialog) ? (
            <Destination
              mode={dialog}
              volumes={dialog === "Move" ? [volume] : writable}
              source={selected}
              submit={mutate}
              close={close}
            />
          ) : (
            <form
              className="modal"
              onSubmit={(e) => {
                e.preventDefault();
                mutate(e.currentTarget.elements.filename?.value);
              }}
            >
              <h2>
                {dialog}
                {dialog === "Delete" ? " permanently?" : ""}
              </h2>
              {dialog === "Delete" ? (
                <p>
                  {single ? basename(first.path) : selected.length + " selected items"} will be removed
                  from this volume for everyone, including any folder contents. This can’t be undone.
                </p>
              ) : (
                <input
                  name="filename"
                  aria-label="Name"
                  autoFocus
                  required
                  maxLength={255}
                  placeholder="Folder name"
                  defaultValue={dialog === "Rename" ? basename(first.path) : ""}
                  onFocus={(e) => e.target.select()}
                />
              )}
              <footer>
                <button type="button" onClick={close}>
                  Cancel
                </button>
                <button className={dialog === "Delete" ? "danger" : "solid"}>
                  {dialog === "New folder" ? "Create" : dialog}
                </button>
              </footer>
            </form>
          )}
        </Modal>
      )}
    </div>
  );
}
createRoot(document.getElementById("root")).render(<Drive />);
