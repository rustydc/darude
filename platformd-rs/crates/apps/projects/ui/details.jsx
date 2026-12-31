import React, { useState } from "react";
import {
  Archive,
  ArchiveRestore,
  ChevronUp,
  ChevronDown,
  MessageSquare,
  Plus,
  Pencil,
  Trash2,
  X,
  CheckSquare,
  ArrowLeft,
  ArrowRight,
  Send,
} from "lucide-react";
import { useBoard, Icon, Dialog, Due, Avatar, Labels, Timestamp, labels } from "./components.jsx";

function EditorOptions() {
  const { editors, me } = useBoard();
  return (
    <>
      <option value="">Unassigned</option>
      {Object.entries(editors).map(([id, name]) => (
        <option value={id} key={id}>
          {name}
          {me === id ? " (you)" : ""}
        </option>
      ))}
    </>
  );
}

export function CardForm({ card, close, finish }) {
  const { submit, board, pending, editors } = useBoard();
  const [original, setOriginal] = useState(card);
  const stale = card && original.version !== card.version;
  const [values, set] = useState(() => ({
    title: card?.title || "",
    notes: card?.notes || "",
    due: card?.due || "",
    labels: card?.labels || "",
    assignee: card?.assignee || "",
  }));
  const field = (name) => ({
    name,
    value: values[name],
    onChange: (e) => set({ ...values, [name]: e.target.value }),
  });
  const existing = [...new Set(board.cards.flatMap(labels))];
  async function save(e) {
    e.preventDefault();
    if (stale) return;
    const list = Number(e.currentTarget.elements.list?.value);
    const result = await submit(
      card
        ? { op: "update", id: card.id, version: original.version, fields: values }
        : { op: "add", list, fields: values },
    );
    if (result) finish(result);
  }
  return (
    <form className="editor" onSubmit={save}>
      <h2>{card ? "Edit card" : "New card"}</h2>
      {card?.archived ? (
        <div className="stale">
          This card was archived. Copy your draft or wait for the card to be restored before saving.
        </div>
      ) : (
        stale && (
          <div className="stale">
            <b>Someone changed this card.</b>
            <p>Your draft is still here. Review the latest details before saving.</p>
            <button
              type="button"
              className="secondary"
              onClick={() => {
                set(
                  Object.fromEntries(
                    Object.keys(values).map((k) => [
                      k,
                      values[k] === original[k] ? card[k] : values[k],
                    ]),
                  ),
                );
                setOriginal(card);
              }}
            >
              Keep my edited fields
            </button>{" "}
            <button type="button" onClick={close}>
              View latest
            </button>
            <p>
              {[card.title, card.due, card.labels, editors[card.assignee]].filter(Boolean).join(" · ")}
            </p>
            <p>{card.notes}</p>
          </div>
        )
      )}
      <label>
        Title
        <input
          data-focus
          required
          maxLength={180}
          placeholder="What needs doing?"
          {...field("title")}
        />
      </label>
      {!card && (
        <label>
          List
          <select name="list">
            {board.lists.map((l) => (
              <option key={l.id} value={l.id}>
                {l.title}
              </option>
            ))}
          </select>
        </label>
      )}
      <div className="pair">
        <label>
          Assigned to
          <select {...field("assignee")}>
            <EditorOptions />
          </select>
        </label>
        <label>
          Due date
          <input type="date" {...field("due")} />
        </label>
      </div>
      <label>
        Labels
        <input {...field("labels")} placeholder="Separate with commas" />
      </label>
      {!!existing.length && (
        <div className="suggest">
          {existing.slice(0, 10).map((l) => {
            const names = values.labels
              .split(",")
              .map((x) => x.trim())
              .filter(Boolean);
            return (
              <button
                type="button"
                key={l}
                aria-pressed={names.includes(l)}
                onClick={() => {
                  set({
                    ...values,
                    labels: (names.includes(l) ? names.filter((x) => x !== l) : [...names, l]).join(
                      ", ",
                    ),
                  });
                }}
              >
                {l}
              </button>
            );
          })}
        </div>
      )}
      <label>
        Notes
        <textarea
          maxLength={16000}
          placeholder="Details, context or links"
          rows={4}
          {...field("notes")}
        />
      </label>
      <footer>
        <button type="button" onClick={close}>
          Cancel
        </button>
        <button disabled={pending || stale || !values.title.trim()} className="primary">
          {card ? "Save changes" : "Create card"}
        </button>
      </footer>
    </form>
  );
}

function Links({ text }) {
  return text.split(/(https?:\/\/[^\s<>"]+)/g).map((part, i) =>
    i % 2 ? (
      <a key={i} href={part} target="_blank" rel="noopener noreferrer">
        {part}
      </a>
    ) : (
      part
    ),
  );
}

function Detail({ card: c, close }) {
  const { board, edit, editors, submit, move, pending } = useBoard();
  const [editing, setEdit] = useState(false);
  const [step, newStep] = useState(""),
    [message, compose] = useState("");
  const canEdit = edit && !c.archived;
  const inList = board.cards.filter((item) => item.list === c.list && !item.archived);
  const position = inList.indexOf(c);
  const checked = c.steps.filter((s) => s.checked).length;
  if (editing && edit)
    return <CardForm card={c} close={() => setEdit(false)} finish={() => setEdit(false)} />;
  async function add(e, op, text, reset) {
    e.preventDefault();
    if (text.trim() && (await submit({ op, id: c.id, text }))) reset("");
  }
  return (
    <div className="detail">
      <div className="eyebrow">
        {c.archived ? "Archived · " : ""}Card #{c.id}
      </div>
      <h2>{c.title}</h2>
      <div className="locations">
        <select
          aria-label="Move to list"
          disabled={!canEdit || pending}
          value={c.list}
          onChange={(e) => move(c, Number(e.target.value))}
        >
          {board.lists.map((l) => (
            <option key={l.id} value={l.id}>
              {l.title}
            </option>
          ))}
        </select>
        {canEdit && (
          <>
            <Icon
              label="Move up"
              disabled={pending || position === 0}
              onClick={() => move(c, c.list, inList[position - 1].id)}
            >
              <ChevronUp />
            </Icon>
            <Icon
              label="Move down"
              disabled={pending || position === inList.length - 1}
              onClick={() => move(c, c.list, inList[position + 2]?.id)}
            >
              <ChevronDown />
            </Icon>
            <button className="secondary" onClick={() => setEdit(true)}>
              <Pencil />
              Edit
            </button>
          </>
        )}
      </div>
      <div className="facts">
        {c.assignee ? (
          <span>
            <Avatar id={c.assignee} />
            {editors[c.assignee]}
          </span>
        ) : (
          <span>Unassigned</span>
        )}
        <Due date={c.due} done={c.list === board.lists.at(-1).id} />
        {c.labels && <Labels card={c} />}
      </div>
      {c.notes && (
        <p className="prose">
          <Links text={c.notes} />
        </p>
      )}
      {(canEdit || c.steps.length > 0) && (
        <section>
          <h3>
            <CheckSquare />
            Checklist{" "}
            {!!c.steps.length && (
              <small>
                {checked} of {c.steps.length}
              </small>
            )}
          </h3>
          {!!c.steps.length && <progress value={checked} max={c.steps.length} />}
          {c.steps.map((s) => (
            <div key={s.id} className="step">
              <label>
                <input
                  type="checkbox"
                  checked={s.checked}
                  disabled={!canEdit || pending}
                  onChange={() => submit({ op: "setStep", id: c.id, step: s.id, checked: !s.checked })}
                />
                <span>{s.text}</span>
              </label>
              {canEdit && (
                <Icon
                  label={"Remove " + s.text}
                  onClick={() => submit({ op: "removeStep", id: c.id, step: s.id, checked: s.checked })}
                >
                  <X />
                </Icon>
              )}
            </div>
          ))}
          {canEdit && (
            <form className="append" onSubmit={(e) => add(e, "addStep", step, newStep)}>
              <input
                placeholder="Add a step"
                maxLength={300}
                value={step}
                onChange={(e) => newStep(e.target.value)}
              />
              <Icon label="Add step" disabled={!step.trim() || pending} type="submit">
                <Plus />
              </Icon>
            </form>
          )}
        </section>
      )}
      <section>
        <h3>
          <MessageSquare />
          Comments <small>{c.comments.length}</small>
        </h3>
        {c.comments.map((m) => (
          <div className="comment" key={m.id}>
            <Avatar id={m.author} />
            <div>
              <b>{editors[m.author]}</b>
              {m.via_api && <small className="api">API</small>} <Timestamp ms={m.at} />
              <p className="prose">
                <Links text={m.text} />
              </p>
            </div>
          </div>
        ))}
        {canEdit && (
          <form className="append" onSubmit={(e) => add(e, "comment", message, compose)}>
            <textarea
              placeholder="Write a comment"
              rows={2}
              value={message}
              maxLength={4000}
              onChange={(e) => compose(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) e.currentTarget.form.requestSubmit();
              }}
            />
            <Icon label="Post comment" disabled={!message.trim() || pending} type="submit">
              <Send />
            </Icon>
          </form>
        )}
      </section>
      <footer>
        <small>Created by {editors[c.creator]}</small>
        {edit && (
          <button
            disabled={pending}
            onClick={async () => {
              if (await submit({ op: "archive", id: c.id, version: c.version, archived: !c.archived }))
                close();
            }}
          >
            {c.archived ? (
              <>
                <ArchiveRestore />
                Restore
              </>
            ) : (
              <>
                <Archive />
                Archive
              </>
            )}
          </button>
        )}
      </footer>
    </div>
  );
}

function Naming({ modal, close }) {
  const { submit, pending, board } = useBoard();
  const [title, set] = useState(modal.current || "");
  const list = modal.list;
  const index = board.lists.findIndex((l) => l.id === list);
  const action = modal.add ? "Add list" : list ? "List settings" : "Rename project";
  async function apply(change) {
    if (await submit(change)) close();
  }
  return (
    <form
      className="editor"
      onSubmit={(e) => {
        e.preventDefault();
        apply(
          modal.add ? { op: "addList", title } : { op: "rename", title, list, current: modal.current },
        );
      }}
    >
      <h2>{action}</h2>
      <label>
        Name
        <input
          data-focus
          onFocus={(e) => e.target.select()}
          value={title}
          maxLength={list || modal.add ? 80 : 100}
          onChange={(e) => set(e.target.value)}
          required
        />
      </label>
      {index !== -1 && index < board.lists.length - 1 && (
        <div className="locations">
          <Icon
            label="Shift list left"
            disabled={index === 0 || pending}
            onClick={() => apply({ op: "shiftList", list, left: true })}
          >
            <ArrowLeft />
          </Icon>
          <Icon
            label="Shift list right"
            disabled={index >= board.lists.length - 2 || pending}
            onClick={() => apply({ op: "shiftList", list, left: false })}
          >
            <ArrowRight />
          </Icon>
          <button
            className="muted"
            type="button"
            disabled={pending || board.lists.length <= 2 || board.cards.some((c) => c.list === list)}
            onClick={() => apply({ op: "removeList", list, current: modal.current })}
          >
            <Trash2 />
            Remove empty list
          </button>
        </div>
      )}
      <footer>
        <button type="button" onClick={close}>
          Cancel
        </button>
        <button disabled={pending || !title.trim()} className="primary">
          {modal.add ? "Add list" : "Save"}
        </button>
      </footer>
    </form>
  );
}

export function ProjectDialog({ modal, close }) {
  const { board, people, me, edit } = useBoard();
  const card = board.cards.find((c) => c.id === modal.card);
  const label = card
    ? "Card details"
    : modal.newCard
      ? "New card"
      : modal.people
        ? "People here"
        : "Project settings";
  return (
    <Dialog close={close} label={label} wide={!!card || modal.newCard}>
      {modal.people ? (
        <>
          <h2>Here now</h2>
          {people.map((p) => (
            <div className="person" key={p.id}>
              <Avatar id={p.id} name={p.name} />
              {p.name}
              {p.id === me ? " (you)" : ""}
            </div>
          ))}
          <p>Use Darude’s Share menu to invite people and agents to this project.</p>
        </>
      ) : card ? (
        <Detail card={card} close={close} />
      ) : edit && modal.newCard ? (
        <CardForm close={close} finish={close} />
      ) : edit ? (
        <Naming modal={modal} close={close} />
      ) : null}
    </Dialog>
  );
}
