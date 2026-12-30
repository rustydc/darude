export const join = (dir, name) => (dir ? dir + "/" + name : name);
export const parent = (path) => path.split("/").slice(0, -1).join("/");
export const basename = (path) => path.split("/").at(-1);
export const ext = (path) => basename(path).split(".").at(-1).toLowerCase();
export const key = (item) => item.id + "/" + item.path;
export const fileURL = (item, inline = false) =>
  "./api/file?" + new URLSearchParams({ id: item.id, path: item.path, inline: inline ? 1 : 0 });

export async function checked(response) {
  if (!response.ok) {
    const detail = await response.json().catch(() => null);
    throw Error(detail?.error || "Drive is unavailable. Please refresh.");
  }
  return response;
}

async function request(op, args, body) {
  const options =
    body === undefined
      ? {}
      : { method: "POST", headers: { "Content-Type": "application/octet-stream" }, body };
  return (await checked(await fetch("./api/" + op + "?" + new URLSearchParams(args), options))).json();
}
export const get = (op, args = {}) => request(op, args);
export const change = (op, { id, path }, args = {}, body = "") =>
  request(op, { id, path, ...args }, body);

export async function listing(id, path) {
  let token = "";
  const files = [];
  do {
    const result = await get("list", { id, path, token });
    for (const item of result.entries) {
      files.push({ ...item, id, path: join(path, item.name) });
    }
    token = result.next;
  } while (token);
  return files;
}

// File and folder pickers, drops and copies all use the same bounded transfer.
export async function upload(id, path, file, progress) {
  const transfer = crypto.randomUUID(),
    chunk = 4 * 1024 * 1024;
  let offset = 0;
  do {
    const end = Math.min(offset + chunk, file.size);
    progress(basename(path), offset, file.size);
    const bytes = await file.slice(offset, end);
    if (bytes.size !== end - offset) throw Error("The source changed during the copy.");
    await change("upload", { id, path }, { transfer, offset, last: end === file.size ? 1 : 0 }, bytes);
    offset = end;
  } while (offset < file.size);
}

export async function copy(item, id, dir, progress) {
  const { size } = await get("stat", { id: item.id, path: item.path });
  await upload(
    id,
    join(dir, basename(item.path)),
    {
      size,
      async slice(start, end) {
        const response = await checked(
          await fetch(fileURL(item), { headers: { Range: "bytes=" + start + "-" + (end - 1) } }),
        );
        return response.blob();
      },
    },
    progress,
  );
}

export const bytes = (n) => {
  if (!n) return "0 B";
  const i = Math.min(4, Math.floor(Math.log(n) / Math.log(1024)));
  return Number((n / 1024 ** i).toFixed(1)) + " " + ["B", "KB", "MB", "GB", "TB"][i];
};
