import React, { useRef, useEffect, useContext, createContext } from "react";
import { X, CalendarDays, Check, CheckSquare, MessageSquare, AlignLeft } from "lucide-react";
export const Project = createContext(null);
export const useBoard = () => useContext(Project);
export function Icon({ label, children, ...rest }) {
  return (
    <button className="icon" type="button" aria-label={label} title={label} {...rest}>
      {children}
    </button>
  );
}
export function Notice() {
  const { error, tell } = useBoard();
  return error ? (
    <div className="notice" role="alert">
      {error}
      <Icon label="Dismiss" onClick={() => tell("")}>
        <X />
      </Icon>
    </div>
  ) : null;
}
export function Dialog({ label, children, close, wide = false }) {
  const ref = useRef();
  useEffect(() => {
    const el = ref.current;
    el.showModal();
    el.querySelector("[data-focus]")?.focus();
    return () => el.close();
  }, []);
  return (
    <dialog
      aria-label={label}
      ref={ref}
      className={wide ? "wide" : ""}
      onCancel={close}
      onClick={(e) => {
        if (e.target === ref.current) close();
      }}
    >
      <section>
        <Icon label="Close" onClick={close}>
          <X />
        </Icon>
        {children}
        <Notice />
      </section>
    </dialog>
  );
}
function color(text) {
  let h = 0;
  for (const c of text) h = (31 * h + c.charCodeAt(0)) | 0;
  return Math.abs(h) % 7;
}
export function Avatar({ id, name }) {
  const { editors } = useBoard();
  name = name || editors[id] || "Guest";
  const initials = name
    .trim()
    .split(/\s+/)
    .slice(0, 2)
    .map((w) => w[0])
    .join("")
    .toUpperCase();
  return (
    <span className={"avatar tone" + color(id)} title={name} aria-label={name}>
      {initials || "?"}
      <img
        alt=""
        loading="lazy"
        src={"./_darude/avatar/" + encodeURIComponent(id) + ".webp"}
        onError={(e) => (e.currentTarget.hidden = true)}
      />
    </span>
  );
}

export function labels(card) {
  return card.labels.split(", ").filter(Boolean);
}
export function Labels({ card }) {
  return (
    <span className="labels">
      {labels(card).map((l) => (
        <span key={l} className={"label tone" + color(l.toLowerCase())}>
          {l}
        </span>
      ))}
    </span>
  );
}

export function localDate(offset = 0) {
  const date = new Date();
  date.setDate(date.getDate() + offset);
  return [
    date.getFullYear(),
    String(date.getMonth() + 1).padStart(2, "0"),
    String(date.getDate()).padStart(2, "0"),
  ].join("-");
}
export function Due({ date, done }) {
  if (!date) return null;
  const today = localDate();
  const full = new Date(date + "T12:00:00");
  const formatted = full.toLocaleDateString(undefined, {
    month: "short",
    day: "numeric",
    year: date.slice(0, 4) !== today.slice(0, 4) ? "numeric" : undefined,
  });
  return (
    <time
      title={date}
      dateTime={date}
      className={!done && date < today ? "late" : !done && date === today ? "today" : ""}
    >
      <CalendarDays />
      {date === today ? "Today" : date === localDate(1) ? "Tomorrow" : formatted}
    </time>
  );
}
export function Timestamp({ ms }) {
  return (
    <time>
      {new Date(ms).toLocaleString(undefined, {
        month: "short",
        day: "numeric",
        hour: "numeric",
        minute: "2-digit",
      })}
    </time>
  );
}
export function Toggle({ card, done }) {
  const { board, edit, move, pending } = useBoard();
  const label = (done ? "Reopen " : "Complete ") + card.title;
  return (
    <button
      type="button"
      disabled={!edit || pending || card.archived}
      title={label}
      aria-label={label}
      className="toggle"
      onClick={() => move(card, done ? board.lists[0].id : board.lists.at(-1).id)}
    >
      <span>{done && <Check />}</span>
    </button>
  );
}

export function Card({ card, done, agenda = false }) {
  const { open, board, edit, drag } = useBoard();
  const checks = card.steps.filter((s) => s.checked).length;
  const list = board.lists.find((l) => l.id === card.list);
  return (
    <article
      className={"card" + (done ? " done" : "")}
      data-card={card.id}
      draggable={edit && !agenda}
      onDragStart={(e) => {
        if (!edit || agenda) return;
        drag.current = card;
        e.dataTransfer.setData("text/plain", card.title);
        e.dataTransfer.effectAllowed = "move";
      }}
      onDragEnd={() => {
        drag.current = null;
        document.querySelector(".target")?.classList.remove("target");
      }}
    >
      <Toggle card={card} done={done} />
      <button className="cardBody" aria-label={card.title} onClick={() => open({ card: card.id })}>
        <span className="cardTitle">{card.title}</span>
        {card.labels && <Labels card={card} />}
        {agenda && <span className="stage">{list.title}</span>}
        {card.due || card.notes || card.steps.length || card.comments.length || card.assignee ? (
          <span className="meta">
            <Due date={card.due} done={done} />
            {card.notes && <AlignLeft aria-label="Notes" />}
            {!!card.steps.length && (
              <span className={checks === card.steps.length ? "checked" : ""}>
                <CheckSquare />
                {checks}/{card.steps.length}
              </span>
            )}
            {!!card.comments.length && (
              <span>
                <MessageSquare />
                {card.comments.length}
              </span>
            )}
            {card.assignee && <Avatar id={card.assignee} />}
          </span>
        ) : null}
      </button>
    </article>
  );
}
