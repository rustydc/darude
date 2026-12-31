import React, { useState, useEffect, useRef, useMemo } from "react";
import { createRoot } from "react-dom/client";
import FullCalendar from "@fullcalendar/react";
import dayGrid from "@fullcalendar/daygrid";
import timeGrid from "@fullcalendar/timegrid";
import interaction from "@fullcalendar/interaction";
import list from "@fullcalendar/list";
import {
  Plus,
  ChevronLeft,
  ChevronRight,
  CalendarDays,
  Clock3,
  MapPin,
  Repeat2,
  Globe2,
  AlignLeft,
  Trash2,
  X,
  RefreshCw,
  Download,
  Upload,
  Smartphone,
  Check,
  CalendarRange,
  ChevronDown,
} from "lucide-react";
import "./style.css";

const plugins = [dayGrid, timeGrid, interaction, list];
const types = { dayGridMonth: "Month", timeGridWeek: "Week", timeGridDay: "Day", listMonth: "Agenda" };
const colors = ["iris", "ocean", "leaf", "sun", "rose", "plum"];
const tz = Intl.DateTimeFormat().resolvedOptions().timeZone || "UTC";
const pad = (x) => String(x).padStart(2, "0");
const ymd = (d) => [d.getFullYear(), pad(d.getMonth() + 1), pad(d.getDate())].join("-");
const date = (s) => new Date(s + "T12:00:00");
function add(s, n) {
  const d = date(s);
  d.setDate(d.getDate() + n);
  return ymd(d);
}
const local = (s) => (s.includes("T") ? new Date(s) : date(s));
const format = (d, opts) => d.toLocaleDateString("en-US", opts);
const time = (d) =>
  d.toLocaleTimeString("en-US", { hour: "numeric", minute: "2-digit" }).replace(":00 ", " ");
const today = () => ymd(new Date());
const localStamp = (d) => ymd(d) + "T" + pad(d.getHours()) + ":" + pad(d.getMinutes());
const stamp = (date, time, day) => (day ? date : date + "T" + time);
const shortly = (d, h) => new Date(d.getTime() + h * 3600000);
const initialView = window.innerWidth < 640 ? "listMonth" : "dayGridMonth";

function Button({ label, children, ...props }) {
  return (
    <button type="button" title={label} aria-label={label} {...props}>
      {children}
    </button>
  );
}
function Modal({ title, onClose, children }) {
  const ref = useRef(null);
  useEffect(() => {
    const d = ref.current;
    d.showModal();
    return () => d.close();
  }, []);
  return (
    <dialog
      ref={ref}
      aria-label={title}
      onCancel={(e) => {
        e.preventDefault();
        onClose();
      }}
    >
      <div className="dialogTitle">
        <h2>{title}</h2>
        <Button label="Close" onClick={onClose}>
          <X />
        </Button>
      </div>
      {children}
    </dialog>
  );
}
function Editor({ item, onClose, onSave, edit }) {
  const [fields, set] = useState(item.fields);
  const [error, fail] = useState("");
  const [working, busy] = useState(false);
  const [removing, remove] = useState(false);
  const update = (values) => set((f) => ({ ...f, ...values }));
  const all = !fields.start.includes("T");
  const start = fields.start.slice(0, 10),
    end = all ? add(fields.end, -1) : fields.end.slice(0, 10);
  const startTime = fields.start.slice(11) || "09:00",
    endTime = fields.end.slice(11) || "10:00";
  const patch = (field, value) => update({ [field]: value });
  const changeTime = (first, d, t) => {
    if (!d || (!all && !t)) return;
    const value = stamp(d, t, all);
    if (first) {
      const delta = local(value) - local(fields.start);
      if (isNaN(delta)) return;
      update({
        start: value,
        end: all
          ? add(fields.end, Math.round(delta / 86400000))
          : localStamp(new Date(local(fields.end).getTime() + delta)),
      });
    } else patch("end", all ? add(d, 1) : value);
  };
  const repeats = {
    "": "Doesn’t repeat",
    "FREQ=DAILY": "Every day",
    "FREQ=WEEKLY": "Every week",
    "FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR": "Every weekday",
    "FREQ=MONTHLY": "Every month",
    "FREQ=YEARLY": "Every year",
  };
  const rule = fields.repeat.split(";COUNT=")[0],
    count = fields.repeat.split(";COUNT=")[1] || "";
  const complex = !(rule in repeats);
  async function save(op) {
    if (working) return;
    busy(true);
    fail("");
    try {
      await onSave({ op, id: item.id, version: item.version, fields });
      onClose();
    } catch (e) {
      fail(e.message);
      busy(false);
    }
  }
  const title = !item.version
    ? "New event"
    : !edit
      ? "Event details"
      : item.fields.repeat
        ? "Edit series"
        : "Edit event";
  return (
    <Modal title={title} onClose={onClose}>
      <form
        onSubmit={(e) => {
          e.preventDefault();
          if (edit) save("save");
        }}
      >
        <fieldset disabled={!edit || working}>
          <input
            autoFocus={!item.version}
            className="titleInput"
            aria-label="Event title"
            required
            maxLength={240}
            placeholder="Add a title"
            value={fields.title}
            onChange={(e) => patch("title", e.target.value)}
          />
          <div className="colors">
            {colors.map((c) => (
              <button
                className={"color " + c}
                type="button"
                key={c}
                aria-label={c}
                aria-pressed={c === fields.color}
                onClick={() => patch("color", c)}
              >
                {c === fields.color && <Check size={15} />}
              </button>
            ))}
          </div>
          <div className="line">
            <Clock3 />
            <label className="toggle">
              All day
              <input
                type="checkbox"
                checked={all}
                onChange={() => {
                  update(
                    all
                      ? { start: start + "T09:00", end: end + "T10:00", zone: tz }
                      : { start, end: add(end, 1) },
                  );
                }}
              />
            </label>
          </div>
          {[true, false].map((first) => {
            const key = first ? "Start" : "End",
              d = first ? start : end,
              t = first ? startTime : endTime;
            return (
              <div className="dates" key={key}>
                <span>{key}</span>
                <input
                  type="date"
                  required
                  aria-label={key + " date"}
                  value={d}
                  onChange={(e) => changeTime(first, e.target.value, t)}
                />
                {!all && (
                  <input
                    type="time"
                    required
                    aria-label={key + " time"}
                    step={t.length > 5 && !t.endsWith(":00") ? 1 : 60}
                    value={t.length > 5 && t.endsWith(":00") ? t.slice(0, 5) : t}
                    onChange={(e) => changeTime(first, d, e.target.value)}
                  />
                )}
              </div>
            );
          })}
          {!all && (
            <div className="line">
              <Globe2 />
              <input
                aria-label="Time zone"
                list="zones"
                placeholder="Time zone"
                value={fields.zone}
                onChange={(e) => patch("zone", e.target.value)}
              />
              <datalist id="zones">
                {["UTC", ...(Intl.supportedValuesOf?.("timeZone") || [])].map((z) => (
                  <option key={z} value={z} />
                ))}
              </datalist>
            </div>
          )}
          <div className="line">
            <Repeat2 />
            <select aria-label="Repeat" value={rule} onChange={(e) => patch("repeat", e.target.value)}>
              {complex && <option value={rule}>Custom repeat</option>}
              {Object.entries(repeats).map(([v, k]) => (
                <option key={v} value={v}>
                  {k}
                </option>
              ))}
            </select>
            {rule && !complex && (
              <input
                type="number"
                className="times"
                min="1"
                max="10000"
                aria-label="Occurrence count"
                placeholder="No limit"
                value={count}
                onChange={(e) =>
                  patch("repeat", rule + (e.target.value ? ";COUNT=" + e.target.value : ""))
                }
              />
            )}
          </div>
          {rule && (
            <small>
              {complex
                ? fields.repeat
                : count
                  ? "Repeats " + count + " times including the first event."
                  : "Repeats until removed."}{" "}
              {item.version && "Changes apply to the whole series."}
            </small>
          )}
          <div className="line">
            <MapPin />
            <input
              aria-label="Location"
              placeholder="Add a location"
              value={fields.location}
              onChange={(e) => patch("location", e.target.value)}
            />
          </div>
          <div className="line notes">
            <AlignLeft />
            <textarea
              rows="2"
              aria-label="Notes"
              placeholder="Add notes"
              value={fields.notes}
              onChange={(e) => patch("notes", e.target.value)}
            />
          </div>
        </fieldset>
        {error && <p role="alert">{error}</p>}
        {edit && (
          <footer>
            {item.version && (
              <Button label="Delete event" className="danger" onClick={() => remove(true)}>
                <Trash2 />
              </Button>
            )}
            <div className="space" />
            {removing ? (
              <>
                <button type="button" onClick={() => remove(false)}>
                  Cancel
                </button>
                <button
                  type="button"
                  className="delete"
                  disabled={working}
                  onClick={() => save("delete")}
                >
                  {item.fields.repeat ? "Delete series" : "Confirm delete"}
                </button>
              </>
            ) : (
              <>
                <button type="button" onClick={onClose}>
                  Cancel
                </button>
                <button type="submit" className="primary" disabled={working}>
                  {item.version ? "Save changes" : "Save event"}
                </button>
              </>
            )}
          </footer>
        )}
      </form>
    </Modal>
  );
}

function Sync({ close, edit, save }) {
  const [result, set] = useState(""),
    [error, fail] = useState(""),
    [working, busy] = useState(false);
  async function upload(e) {
    const file = e.target.files[0];
    e.target.value = "";
    if (!file) return;
    fail("");
    busy(true);
    set("");
    try {
      if (file.size > 4 * 1024 * 1024) throw Error("Choose an ICS file under 4 MiB.");
      const { result } = await save({ op: "import", data: await file.text() });
      set(
        "Imported " +
          result +
          " event" +
          (result === "1" ? "" : "s") +
          ". Existing events were skipped.",
      );
    } catch (e) {
      fail(e.message);
    } finally {
      busy(false);
    }
  }
  return (
    <Modal title="Sync & import" onClose={close}>
      <div className="sync">
        <h3>
          <Smartphone />
          CalDAV
        </h3>
        <p>
          In Darude, open this grain’s details and choose <strong>Device passwords</strong>. Create one
          for each device.
        </p>
        <p>
          Add a CalDAV account in your calendar app using the server URL, username and device password
          shown there. Use the full URL, including the final slash.
        </p>
        <h3>
          <CalendarRange />
          Calendar files
        </h3>
        <p>
          Download all events as an iCalendar file.
          {edit && " Import adds new events and skips existing IDs."}
        </p>
        <div className="actions">
          <a href="./calendar.ics" download>
            <Download />
            Export .ics
          </a>
          {edit && (
            <label className="primary">
              <Upload />
              {working ? "Importing…" : "Import .ics"}
              <input
                hidden
                type="file"
                accept=".ics,text/calendar"
                disabled={working}
                onChange={upload}
              />
            </label>
          )}
        </div>
        {error && <p role="alert">{error}</p>}
        {result && <p role="status">{result}</p>}
      </div>
    </Modal>
  );
}

function Mini({ anchor, events, move }) {
  const first = anchor.slice(0, 7) + "-01";
  const initial = add(first, -date(first).getDay());
  const days = new Set(events.map((e) => ymd(local(e.start))));
  const monthStep = (n) => {
    const d = date(first);
    d.setMonth(d.getMonth() + n);
    move(ymd(d), false);
  };
  return (
    <div className="mini">
      <div className="row">
        <strong>{format(date(first), { month: "long", year: "numeric" })}</strong>
        <div className="space" />
        <Button label="Previous month" onClick={() => monthStep(-1)}>
          <ChevronLeft />
        </Button>
        <Button label="Next month" onClick={() => monthStep(1)}>
          <ChevronRight />
        </Button>
      </div>
      <div className="miniGrid">
        {"SMTWTFS".split("").map((x, i) => (
          <span key={i}>{x}</span>
        ))}
        {Array.from({ length: 42 }, (_, i) => {
          const d = add(initial, i);
          return (
            <button
              key={d}
              type="button"
              title={d}
              className={[
                d === today() ? "now" : "",
                d === anchor ? "selected" : "",
                d.slice(0, 7) !== first.slice(0, 7) ? "outside" : "",
                days.has(d) ? "marked" : "",
              ].join(" ")}
              onClick={() => move(d, true)}
            >
              {+d.slice(8)}
            </button>
          );
        })}
      </div>
    </div>
  );
}

function Sidebar({ events, anchor, move, open }) {
  const now = new Date();
  const active = anchor.slice(0, 7) === today().slice(0, 7);
  const next = events.filter((e) =>
    active
      ? e.end.includes("T")
        ? local(e.end) > now
        : e.end > today()
      : e.end.slice(0, 10) >= anchor,
  );
  return (
    <aside>
      <Mini anchor={anchor} move={move} events={events} />
      <div className="upcoming">
        <h3>{active ? "Up next" : "On the calendar"}</h3>
        {!next.length && <p className="subtle">No upcoming events in this view.</p>}
        {next.slice(0, 8).map((e, i) => {
          const day = ymd(local(e.start));
          return (
            <React.Fragment key={i}>
              {(!i || ymd(local(next[i - 1].start)) !== day) && (
                <h4>
                  {day === today()
                    ? "Today"
                    : day === add(today(), 1)
                      ? "Tomorrow"
                      : format(date(day), { weekday: "short", month: "short", day: "numeric" })}
                </h4>
              )}
              <button className={"next " + e.color} onClick={() => open(e.id)}>
                <i />
                <div>
                  <strong>{e.title || "Untitled event"}</strong>
                  <span>
                    {e.start.includes("T")
                      ? time(local(e.start)) + " – " + time(local(e.end))
                      : "All day"}
                  </span>
                </div>
              </button>
            </React.Fragment>
          );
        })}
      </div>
      <div className="zone">
        <Globe2 />
        {tz.replaceAll("_", " ")}
      </div>
    </aside>
  );
}

function eventLabel({ event: e, timeText, view }) {
  const list = view.type === "listMonth",
    grid = view.type === "dayGridMonth";
  return (
    <div className="eventInner">
      {grid && !e.allDay && <i />}
      {!list && timeText && <span>{timeText}</span>}
      <strong>{e.title || "Untitled event"}</strong>
      {!grid && e.extendedProps.location && <small>{e.extendedProps.location}</small>}
    </div>
  );
}

const empty = { masters: {}, events: [] };
function App() {
  const ref = useRef(null);
  const [visible, show] = useState(null),
    [state, set] = useState(empty),
    [error, fail] = useState("");
  const [editing, editor] = useState(null),
    [sync, toggle] = useState(false),
    [reload, tick] = useState(0);
  const api = () => ref.current?.getApi();
  const view = visible?.view.type || initialView;
  const anchor = visible ? ymd(api().getDate()) : today();
  const from = visible && add(ymd(visible.start), -1),
    to = visible && add(ymd(visible.end), 1);
  // Start the agenda at today, without resetting scroll on live updates.
  const [loadedRange, setRange] = useState("");
  function scrollAgenda() {
    const rows = document.querySelectorAll(".fc-list-day[data-date]");
    const upcoming = Array.from(rows).find((row) => row.dataset.date >= today());
    if (upcoming) upcoming.scrollIntoView({ block: "start" });
  }
  useEffect(() => {
    if (view !== "listMonth" || loadedRange !== from || anchor.slice(0, 7) !== today().slice(0, 7))
      return;
    const frame = requestAnimationFrame(scrollAgenda);
    return () => cancelAnimationFrame(frame);
  }, [view, from, loadedRange]);
  useEffect(() => {
    if (!visible) return;
    const control = new AbortController(),
      signal = control.signal;
    let timer;
    async function load() {
      while (!signal.aborted) {
        try {
          const response = await fetch("./state?from=" + from + "&to=" + to, { signal });
          if (!response.ok) {
            if ([401, 403].includes(response.status)) {
              set(empty);
              editor(null);
              toggle(false);
            }
            throw Error((await response.json()).error || "Calendar unavailable. Check your access.");
          }
          const data = await response.json();
          if (signal.aborted) return;
          set(data);
          setRange(from);
          fail("");
          const wait = await fetch("./wait?revision=" + data.revision, { signal });
          if (!wait.ok) throw Error("Unable to refresh. Retrying…");
        } catch (e) {
          if (signal.aborted) return;
          fail(e.message);
          timer = setTimeout(load, 5000);
          return;
        }
      }
    }
    load();
    return () => {
      control.abort();
      clearTimeout(timer);
    };
  }, [from, to, reload]);
  async function save(change) {
    const r = await fetch("./edit", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ me: state.me, change }),
    });
    const data = await r.json();
    if (!r.ok) throw Error(data.error || "Couldn’t save the event.");
    tick((x) => x + 1);
    return data;
  }
  function create(d, until, all = false) {
    if (!state.edit) return;
    const now = new Date();
    if (!d) {
      const onScreen = now >= visible.start && now < visible.end;
      d = onScreen ? shortly(now, 1) : date(anchor);
      d.setMinutes(0, 0, 0);
      if (!onScreen) d.setHours(9);
    }
    const start = all ? ymd(d) : localStamp(d);
    const end = all ? (until ? ymd(until) : add(start, 1)) : localStamp(until || shortly(d, 1));
    editor({
      id: crypto.randomUUID(),
      version: "",
      fields: {
        title: "",
        start,
        end,
        zone: tz,
        repeat: "",
        location: "",
        notes: "",
        color: colors[0],
      },
    });
  }
  function open(id) {
    if (state.masters[id]) editor({ id, ...state.masters[id] });
  }
  const events = useMemo(
    () => state.events.map(({ color, ...e }) => ({ ...e, classNames: [color], display: "block" })),
    [state.events],
  );
  return (
    <>
      <header>
        <div className="brand">
          <img alt="" src="./icon.svg" />
          Calendar
        </div>
        <div className="navigate">
          <button
            className="today"
            onClick={() => {
              api().today();
              if (view === "listMonth") requestAnimationFrame(scrollAgenda);
            }}
          >
            Today
          </button>
          <Button label="Previous" onClick={() => api().prev()}>
            <ChevronLeft />
          </Button>
          <Button label="Next" onClick={() => api().next()}>
            <ChevronRight />
          </Button>
          <h1>{visible?.view.title}</h1>
        </div>
        <div className="tools">
          <div className="switch">
            {Object.entries(types).map(([v, label]) => (
              <button key={v} aria-pressed={v === view} onClick={() => api().changeView(v)}>
                {label}
              </button>
            ))}
          </div>
          <div className="selectView">
            <select
              value={view}
              aria-label="Calendar view"
              onChange={(e) => api().changeView(e.target.value)}
            >
              {Object.entries(types).map(([v, label]) => (
                <option key={v} value={v}>
                  {label}
                </option>
              ))}
            </select>
            <ChevronDown />
          </div>
          {state.view && (
            <Button label="Sync & import" onClick={() => toggle(true)}>
              <RefreshCw />
            </Button>
          )}
          {state.edit ? (
            <Button label="New event" className="primary new" onClick={() => create()}>
              <Plus />
              <span>New event</span>
            </Button>
          ) : (
            state.me && <span className="mode">{state.view ? "View only" : "Free / busy"}</span>
          )}
        </div>
      </header>
      <main>
        <Sidebar
          anchor={anchor}
          events={state.events}
          open={open}
          move={(d, day) => (day ? api().changeView("timeGridDay", d) : api().gotoDate(d))}
        />
        <section className="calendar">
          <FullCalendar
            ref={ref}
            plugins={plugins}
            headerToolbar={false}
            initialView={initialView}
            height="100%"
            datesSet={show}
            events={events}
            fixedWeekCount={false}
            dayMaxEvents={true}
            nowIndicator={true}
            scrollTime="06:45:00"
            navLinks={true}
            expandRows={true}
            stickyHeaderDates={true}
            dayHeaderFormat={
              view === "dayGridMonth" ? { weekday: "short" } : { weekday: "short", day: "numeric" }
            }
            eventTimeFormat={{
              hour: "numeric",
              minute: "2-digit",
              omitZeroMinute: true,
              meridiem: "short",
            }}
            selectable={Boolean(state.edit)}
            selectMirror={true}
            selectMinDistance={5}
            select={(e) => {
              create(e.start, e.end, e.allDay);
              api().unselect();
            }}
            dateClick={(e) => create(e.date, null, e.allDay)}
            eventClick={(e) => open(e.event.id)}
            eventContent={eventLabel}
            eventDidMount={({ event, el }) => {
              el.title = event.title;
              if (event.id) {
                el.tabIndex = 0;
                el.setAttribute("role", "button");
                el.addEventListener("keydown", (e) => {
                  if (e.key === "Enter" || e.key === " ") {
                    e.preventDefault();
                    el.click();
                  }
                });
              }
            }}
            noEventsContent={() => (
              <div className="blank">
                <CalendarDays />
                <strong>No events this month</strong>
                {state.edit && <button onClick={() => create()}>Add an event</button>}
              </div>
            )}
          />
        </section>
      </main>
      {error && (
        <div className="error" role="alert">
          {error}
        </div>
      )}
      {editing && (
        <Editor edit={state.edit} item={editing} onSave={save} onClose={() => editor(null)} />
      )}
      {sync && <Sync edit={state.edit} save={save} close={() => toggle(false)} />}
    </>
  );
}
createRoot(document.getElementById("root")).render(<App />);
