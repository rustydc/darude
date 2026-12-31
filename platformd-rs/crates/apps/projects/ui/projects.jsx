import React, { useState, useRef, useEffect } from "react";
import { createRoot } from "react-dom/client";
import {
  Columns3,
  CalendarDays,
  Activity,
  Archive,
  Plus,
  Search,
  ListFilter,
  MoreHorizontal,
  Pencil,
  LockKeyhole,
  X,
  Layers,
  CheckCheck,
  Inbox,
  Timer,
  SquarePlus,
} from "lucide-react";
import {
  Project,
  useBoard,
  Card,
  Icon,
  Notice,
  labels,
  Avatar,
  Timestamp,
  localDate,
} from "./components.jsx";
import { ProjectDialog } from "./details.jsx";
import { useProject } from "./useProject.js";
import "./style.css";

function List({ list, items, index, empty }) {
  const { edit, pending, submit, open, move, drag } = useBoard();
  const [adding, show] = useState(false),
    [title, set] = useState("");
  const quick = useRef();
  useEffect(() => {
    if (adding) quick.current?.focus();
  }, [adding]);
  async function add(e) {
    e.preventDefault();
    if (!title.trim()) return;
    if (await submit({ op: "add", list: list.id, fields: { title } })) {
      set("");
      show(false);
    }
  }
  function target(e) {
    const rows = [...e.currentTarget.querySelectorAll("article")];
    return (
      rows.find((row) => {
        const r = row.getBoundingClientRect();
        return Number(row.dataset.card) !== drag.current.id && e.clientY < r.top + r.height / 2;
      }) || e.currentTarget.querySelector(".end")
    );
  }
  return (
    <section
      className={"column " + (list.done ? "complete" : "color" + (index % 4))}
      aria-label={list.title}
      onDragOver={(e) => {
        if (!drag.current) return;
        e.preventDefault();
        document.querySelector(".target")?.classList.remove("target");
        target(e).classList.add("target");
      }}
      onDrop={(e) => {
        if (!drag.current) return;
        e.preventDefault();
        const before = Number(target(e).dataset.card || 0);
        document.querySelector(".target")?.classList.remove("target");
        move(drag.current, list.id, before);
        drag.current = null;
      }}
    >
      <header>
        <i />
        <h2>{list.title}</h2>
        <span className="count">{items.length}</span>
        {edit && (
          <>
            <Icon
              label={"Manage " + list.title}
              onClick={() => open({ list: list.id, current: list.title })}
            >
              <MoreHorizontal />
            </Icon>
            <Icon label={"Add to " + list.title} onClick={() => show(true)}>
              <Plus />
            </Icon>
          </>
        )}
      </header>
      <div className="stack">
        {items.map((c) => (
          <Card key={c.id} card={c} done={list.done} />
        ))}
        <div className="end" />
        {!items.length && !adding && (
          <div className="slot">
            {list.done ? <CheckCheck /> : index === 0 ? <Inbox /> : <Timer />}
            <p>
              {!empty
                ? "No matching cards"
                : list.done
                  ? "Completed cards land here"
                  : index === 0
                    ? "Capture the next task"
                    : "Move work here as you start"}
            </p>
          </div>
        )}
        {edit &&
          (adding ? (
            <form className="quick" onSubmit={add}>
              <input
                ref={quick}
                value={title}
                required
                maxLength={180}
                placeholder="Card title"
                onChange={(e) => set(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Escape") show(false);
                }}
              />
              <footer>
                <button type="button" onClick={() => show(false)}>
                  Cancel
                </button>
                <button className="primary" disabled={!title.trim() || pending}>
                  Add card
                </button>
              </footer>
            </form>
          ) : (
            <button className="add" onClick={() => show(true)}>
              <Plus />
              Add card
            </button>
          ))}
      </div>
    </section>
  );
}

function Feed() {
  const { board, editors, open } = useBoard();
  return (
    <div className="stream">
      {!board.activity.length && <Empty message="Changes and comments will appear here." />}
      {[...board.activity].reverse().map((e) => (
        <div className="event" key={e.revision}>
          <Avatar id={e.author} />
          <div>
            <b>{editors[e.author]}</b>
            {e.via_api && <small className="api">API</small>} {e.action}{" "}
            {e.card ? (
              <button onClick={() => open({ card: e.card })}>{e.title}</button>
            ) : (
              <b>{e.title}</b>
            )}
            {e.assigned_to && (
              <>
                {" "}
                · Assigned to <b>{editors[e.assigned_to]}</b>
              </>
            )}
            <Timestamp ms={e.at} />
          </div>
        </div>
      ))}
    </div>
  );
}

function Empty({ message }) {
  return (
    <div className="empty">
      <Layers />
      <p>{message}</p>
    </div>
  );
}
function Agenda({ cards, archive }) {
  const { board } = useBoard();
  const groups = new Map(),
    today = localDate(),
    week = localDate(7);
  const done = board.lists.at(-1).id;
  for (const c of [...cards].sort((a, b) => (a.due || "z").localeCompare(b.due || "z"))) {
    const section = archive
      ? "Archived cards"
      : c.list === done
        ? "Completed"
        : !c.due
          ? "No due date"
          : c.due < today
            ? "Overdue"
            : c.due === today
              ? "Today"
              : c.due <= week
                ? "Next 7 days"
                : "Later";
    if (!groups.has(section)) groups.set(section, []);
    groups.get(section).push(c);
  }
  return (
    <div className="stream">
      {!cards.length && <Empty message={archive ? "No archived cards." : "No cards to show."} />}
      {["Overdue", "Today", "Next 7 days", "Later", "No due date", "Completed", "Archived cards"].map(
        (section) => {
          const items = groups.get(section);
          return (
            items && (
              <section key={section} className="agenda">
                <h2>
                  {section}
                  <span className="count">{items.length}</span>
                </h2>
                {items.map((c) => (
                  <Card card={c} done={c.list === done} key={c.id} agenda />
                ))}
              </section>
            )
          );
        },
      )}
    </div>
  );
}

const views = { Board: Columns3, Agenda: CalendarDays, Activity, Archive };
const blank = { who: "", tag: "", due: "" };
function Filters({ filter, set, close }) {
  const { board, editors, me } = useBoard();
  const tags = [...new Set(board.cards.flatMap(labels))].sort();
  const field = (key) => ({
    value: filter[key],
    onChange: (e) => set({ ...filter, [key]: e.target.value }),
  });
  return (
    <>
      <button className="backdrop" aria-label="Close filters" onClick={close} />
      <section className="filters">
        <h3>
          Filter cards{" "}
          <Icon label="Close" onClick={close}>
            <X />
          </Icon>
        </h3>
        <label>
          Assigned to
          <select {...field("who")}>
            <option value="">Anyone</option>
            <option value="none">Unassigned</option>
            {Object.entries(editors).map(([id, name]) => (
              <option value={id} key={id}>
                {id === me ? "Me" : name}
              </option>
            ))}
          </select>
        </label>
        <label>
          Label
          <select {...field("tag")}>
            <option value="">All labels</option>
            {tags.map((t) => (
              <option key={t}>{t}</option>
            ))}
          </select>
        </label>
        <label>
          Due date
          <select {...field("due")}>
            <option value="">Any time</option>
            <option value="late">Overdue</option>
            <option value="soon">Next 7 days</option>
            <option value="none">No due date</option>
          </select>
        </label>
        <footer>
          <button onClick={() => set(blank)}>Clear filters</button>
          <button className="primary" onClick={close}>
            Done
          </button>
        </footer>
      </section>
    </>
  );
}

function App() {
  const project = useProject();
  const { state, status, pending, tell, submit } = project;
  const [view, setView] = useState("Board"),
    [modal, setModal] = useState(null);
  const [query, search] = useState(""),
    [filter, setFilter] = useState(blank),
    [filtering, show] = useState(false);
  const drag = useRef(null),
    input = useRef();
  useEffect(() => {
    document.title = state ? state.board.title + " · Projects" : "Projects";
    const keys = (e) => {
      if (modal) return;
      if (e.key === "Escape") {
        show(false);
        search("");
      }
      if (e.key === "/" && !["TEXTAREA", "INPUT", "SELECT"].includes(e.target.tagName)) {
        e.preventDefault();
        input.current?.focus();
      }
    };
    document.addEventListener("keydown", keys);
    return () => document.removeEventListener("keydown", keys);
  }, [modal, state]);
  if (!state)
    return (
      <div className="loading">
        <img src="./icon.svg" alt="Projects" />
        {status}
      </div>
    );
  const { board, people, edit } = state;
  const done = board.lists.at(-1).id;
  const active = board.cards.filter((c) => !c.archived),
    finished = active.filter((c) => c.list === done).length;
  const count = Object.values(filter).filter(Boolean).length;
  const today = localDate(),
    week = localDate(7),
    needle = query.trim().toLowerCase();
  const matches = board.cards.filter((c) => {
    if (c.archived !== (view === "Archive")) return false;
    if (filter.who && c.assignee !== (filter.who === "none" ? "" : filter.who)) return false;
    if (filter.tag && !labels(c).includes(filter.tag)) return false;
    if (filter.due === "none" && c.due) return false;
    if (filter.due === "late" && (!c.due || c.list === done || c.due >= today)) return false;
    if (filter.due === "soon" && (c.due < today || c.due > week || c.list === done)) return false;
    return (
      !needle ||
      [
        c.title,
        c.notes,
        c.labels,
        ...c.comments.map((m) => m.text),
        ...c.steps.map((s) => s.text),
      ].some((s) => s.toLowerCase().includes(needle))
    );
  });
  function open(value) {
    tell("");
    setModal(value);
  }
  function reset() {
    search("");
    setFilter(blank);
  }
  function move(c, list, before = 0) {
    return submit({ op: "move", id: c.id, version: c.version, list, before });
  }
  const value = { ...project, ...state, open, move, drag };
  return (
    <Project.Provider value={value}>
      <header className="top">
        <img src="./icon.svg" width="38" alt="Projects" />
        <button
          disabled={!edit}
          className="projectTitle"
          aria-label="Rename project"
          onClick={() => open({ list: 0, current: board.title })}
        >
          <h1>{board.title}</h1>
          {edit && <Pencil />}
        </button>
        {active.length > 0 && (
          <div className="meter">
            <progress value={finished} max={active.length} />
            <span>
              {finished} of {active.length} done
            </span>
          </div>
        )}
        <div className="spacer" />
        {status && <small>{status}</small>}
        <button
          className="people"
          onClick={() => open({ people: true })}
          aria-label="People here"
          title="People here"
        >
          {people.slice(0, 4).map((p) => (
            <Avatar key={p.id} id={p.id} name={p.name} />
          ))}
          {people.length > 4 && <small>+{people.length - 4}</small>}
        </button>
        {edit ? (
          <button
            className="primary"
            aria-label="New card"
            disabled={pending}
            onClick={() => {
              reset();
              if (["Archive", "Activity"].includes(view)) setView("Board");
              open({ newCard: true });
            }}
          >
            <Plus />
            <span>New card</span>
          </button>
        ) : (
          <small className="read">
            <LockKeyhole />
            View only
          </small>
        )}
      </header>
      <div className="bar">
        <nav>
          {Object.entries(views).map(([v, I]) => (
            <button
              aria-current={v === view}
              key={v}
              onClick={() => {
                setView(v);
                reset();
                tell("");
              }}
            >
              <I />
              {v}
            </button>
          ))}
        </nav>
        {view !== "Activity" && (
          <div className="tools">
            <label className="search">
              <Search />
              <input
                ref={input}
                placeholder="Search cards"
                type="search"
                value={query}
                onChange={(e) => search(e.target.value)}
              />
            </label>
            <button aria-pressed={count > 0} className="secondary" onClick={() => show(!filtering)}>
              <ListFilter />
              Filter{count > 0 ? " · " + count : ""}
            </button>
            {filtering && <Filters filter={filter} set={setFilter} close={() => show(false)} />}
            {view === "Board" && edit && (
              <button className="secondary" onClick={() => open({ add: true })}>
                <SquarePlus />
                Add list
              </button>
            )}
          </div>
        )}
      </div>
      {!modal && <Notice />}
      <main className={view === "Board" ? "board" : ""}>
        {view === "Board" ? (
          board.lists.map((l, i) => (
            <List
              key={l.id}
              list={l}
              items={matches.filter((c) => c.list === l.id)}
              index={i}
              empty={!count && !needle}
            />
          ))
        ) : view === "Activity" ? (
          <Feed />
        ) : (
          <Agenda cards={matches} archive={view === "Archive"} />
        )}
      </main>
      {modal && <ProjectDialog key={modal.card || "form"} modal={modal} close={() => open(null)} />}
    </Project.Provider>
  );
}
createRoot(document.getElementById("root")).render(<App />);
