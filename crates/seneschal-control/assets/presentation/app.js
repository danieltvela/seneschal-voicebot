const state = {
  documents: new Map(),
  revision: 0,
  snapshotLoaded: false,
  selectedId: null,
  selectedVersion: null,
  followLatest: true,
  source: null,
  sourceOpenedOnce: false,
  pendingEvents: [],
  resyncing: false,
  resyncRequested: false,
  loginVisible: false,
  selectSeq: 0,
};

const els = {};

function cacheElements() {
  for (const id of [
    "login-view",
    "login-form",
    "access-token",
    "login-error",
    "board-view",
    "document-list",
    "empty-list",
    "document-count",
    "empty-viewer",
    "document-view",
    "document-title",
    "document-meta",
    "document-actions",
    "document-content",
    "connection",
    "follow-latest",
    "logout",
  ]) {
    els[id] = document.getElementById(id);
  }
}

function el(tag, className, text) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined && text !== null) node.textContent = text;
  return node;
}

function setConnection(connected, label) {
  els.connection.textContent = label;
  els.connection.classList.toggle("status-online", connected);
  els.connection.classList.toggle("status-offline", !connected);
}

function showLogin(message) {
  state.loginVisible = true;
  els["login-view"].hidden = false;
  els["board-view"].hidden = true;
  els.logout.hidden = true;
  if (message) {
    els["login-error"].textContent = message;
    els["login-error"].hidden = false;
  } else {
    els["login-error"].hidden = true;
  }
  closeEvents();
  setConnection(false, "Sin sesión");
}

function showBoard() {
  state.loginVisible = false;
  els["login-view"].hidden = true;
  els["board-view"].hidden = false;
  els.logout.hidden = false;
  els["login-error"].hidden = true;
}

function resetBoard() {
  state.documents = new Map();
  state.revision = 0;
  state.snapshotLoaded = false;
  state.selectedId = null;
  state.selectedVersion = null;
  state.pendingEvents = [];
  state.sourceOpenedOnce = false;
  renderList();
  clearViewer();
}

async function requestJson(url, options = {}) {
  const response = await fetch(url, {
    cache: "no-store",
    credentials: "same-origin",
    ...options,
  });
  if (response.status === 401) {
    showLogin("La sesión ha caducado. Introduce el token de nuevo.");
    const error = new Error("unauthorized");
    error.status = 401;
    throw error;
  }
  return response;
}

async function checkExistingSession() {
  try {
    const response = await fetch("/presentation/api/snapshot", {
      cache: "no-store",
      credentials: "same-origin",
    });
    if (response.status === 401) {
      showLogin();
      return;
    }
    if (!response.ok) {
      showLogin("No se pudo consultar el tablero.");
      return;
    }
    showBoard();
    await startBoard();
  } catch {
    showLogin("No se pudo conectar con Seneschal.");
  }
}

async function login(event) {
  event.preventDefault();
  const token = els["access-token"].value;
  els["login-error"].hidden = true;
  try {
    const response = await fetch("/presentation/session", {
      method: "POST",
      cache: "no-store",
      credentials: "same-origin",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ token }),
    });
    if (response.status === 204) {
      els["access-token"].value = "";
      showBoard();
      resetBoard();
      await startBoard();
      return;
    }
    if (response.status === 429) {
      throw new Error("Demasiados intentos fallidos. Espera un minuto antes de reintentar.");
    }
    throw new Error("Token de acceso incorrecto.");
  } catch (error) {
    els["login-error"].textContent =
      error instanceof Error ? error.message : "No se pudo iniciar sesión.";
    els["login-error"].hidden = false;
  }
}

async function logout() {
  try {
    await fetch("/presentation/logout", {
      method: "POST",
      cache: "no-store",
      credentials: "same-origin",
    });
  } catch {
    // The local state is cleared even if the daemon went away.
  }
  resetBoard();
  showLogin();
}

function closeEvents() {
  if (state.source) {
    state.source.close();
    state.source = null;
  }
}

function openEvents() {
  closeEvents();
  const source = new EventSource("/presentation/api/events", {
    withCredentials: true,
  });
  state.source = source;
  source.onopen = () => {
    setConnection(true, "En directo");
    if (!state.sourceOpenedOnce) {
      state.sourceOpenedOnce = true;
    } else {
      // A reconnect may have missed events while the browser was offline.
      void refreshSnapshot();
    }
  };
  source.onerror = () => {
    setConnection(false, "Reconectando…");
  };
  source.addEventListener("board", (event) => {
    let payload;
    try {
      payload = JSON.parse(event.data);
    } catch {
      return;
    }
    if (!state.snapshotLoaded) {
      state.pendingEvents.push(payload);
      return;
    }
    applyEvent(payload);
  });
}

async function startBoard() {
  state.snapshotLoaded = false;
  state.pendingEvents = [];
  state.sourceOpenedOnce = false;
  openEvents();
  await refreshSnapshot();
}

async function refreshSnapshot() {
  if (state.resyncing) {
    state.resyncRequested = true;
    return;
  }
  state.resyncing = true;
  const hadSnapshot = state.snapshotLoaded;
  state.snapshotLoaded = false;
  try {
    const response = await requestJson("/presentation/api/snapshot");
    if (!response.ok) throw new Error("snapshot unavailable");
    const snapshot = await response.json();
    const previous = state.documents;
    const next = new Map();
    for (const doc of snapshot.documents ?? []) {
      next.set(doc.id, doc);
    }
    state.documents = next;
    state.revision = Number(snapshot.revision) || 0;
    state.snapshotLoaded = true;

    const pending = state.pendingEvents;
    state.pendingEvents = [];
    renderList();
    reconcileSelection(previous);
    for (const event of pending) {
      applyEvent(event);
    }
  } catch (error) {
    state.snapshotLoaded = hadSnapshot;
    if (error?.status !== 401) {
      setConnection(false, "Sin conexión");
    }
  } finally {
    state.resyncing = false;
    if (state.resyncRequested) {
      state.resyncRequested = false;
      void refreshSnapshot();
    }
  }
}

function reconcileSelection(previous) {
  if (state.selectedId && !state.documents.has(state.selectedId)) {
    state.selectedId = null;
    state.selectedVersion = null;
    clearViewer();
  }
  if (state.followLatest) {
    const newest = newestDocument();
    if (newest && newest.id !== state.selectedId) {
      void selectDocument(newest.id, { fromEvent: true });
      return;
    }
  }
  if (state.selectedId) {
    const doc = state.documents.get(state.selectedId);
    const before = previous.get(state.selectedId);
    if (doc && (!before || before.version !== doc.version)) {
      void selectDocument(doc.id, { fromEvent: true });
    }
  } else if (!state.followLatest && newestDocument()) {
    // Keep the empty state until the user picks a document.
  }
}

function newestDocument() {
  let newest = null;
  for (const doc of state.documents.values()) {
    if (!newest || doc.revision > newest.revision) newest = doc;
  }
  return newest;
}

function applyEvent(event) {
  if (!event || typeof event.type !== "string") return;
  if (event.type === "resync") {
    const revision = Number(event.revision) || 0;
    if (!state.snapshotLoaded || revision > state.revision) {
      void refreshSnapshot();
    }
    return;
  }
  const revision = Number(event.revision) || 0;
  if (state.snapshotLoaded) {
    if (revision <= state.revision) return;
    if (revision > state.revision + 1) {
      // A revision gap means at least one event was missed: resync.
      void refreshSnapshot();
      return;
    }
  }
  state.revision = revision;

  if (event.type === "document_published" && event.document) {
    const doc = event.document;
    state.documents.set(doc.id, doc);
    renderList();
    if (state.followLatest) {
      void selectDocument(doc.id, { fromEvent: true });
    } else if (state.selectedId === doc.id) {
      void selectDocument(doc.id, { fromEvent: true });
    }
    return;
  }

  if (event.type === "document_evicted") {
    const id = event.document_id;
    state.documents.delete(id);
    renderList();
    if (state.selectedId === id) {
      state.selectedId = null;
      state.selectedVersion = null;
      clearViewer();
      if (state.followLatest) {
        const newest = newestDocument();
        if (newest) void selectDocument(newest.id, { fromEvent: true });
      }
    }
  }
}

function formatTime(value) {
  if (!value) return "";
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return "";
  return date.toLocaleString();
}

function kindLabel(kind) {
  switch (kind) {
    case "text":
      return "Texto";
    case "markdown":
      return "Markdown";
    case "html":
      return "HTML";
    case "link":
      return "Enlace";
    case "blob":
      return "Multimedia";
    default:
      return kind || "Contenido";
  }
}

function originLabel(origin) {
  switch (origin) {
    case "deep_worker":
      return "Resultado automático";
    case "external_task":
      return "Tarea externa";
    case "concierge":
      return "Conserje";
    default:
      return origin || "";
  }
}

function formatBytes(bytes) {
  if (!Number.isFinite(bytes)) return "";
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

function renderList() {
  const list = els["document-list"];
  list.replaceChildren();
  const documents = [...state.documents.values()].sort((a, b) => b.revision - a.revision);
  els["document-count"].textContent = String(documents.length);
  els["empty-list"].hidden = documents.length > 0;

  for (const doc of documents) {
    const button = el("button", "document-button");
    button.type = "button";
    button.setAttribute(
      "aria-current",
      doc.id === state.selectedId ? "true" : "false",
    );
    button.append(el("span", "document-button-title", doc.title));
    const meta = el("span", "document-button-meta");
    meta.append(
      el("span", "", kindLabel(doc.kind)),
      el("span", "", `v${doc.version}`),
      el("span", "", formatTime(doc.updated_at)),
    );
    button.append(meta);
    button.addEventListener("click", () => {
      state.followLatest = false;
      els["follow-latest"].checked = false;
      void selectDocument(doc.id, { fromEvent: false });
    });
    list.append(button);
  }
}

function clearViewer() {
  els["document-view"].hidden = true;
  els["empty-viewer"].hidden = false;
  els["document-content"].replaceChildren();
  els["document-actions"].replaceChildren();
}

function actionLink(label, href, { download = false, newTab = true } = {}) {
  const link = el("a", "button subtle", label);
  link.href = href;
  if (newTab) {
    link.target = "_blank";
    link.rel = "noopener noreferrer";
  }
  if (download) link.setAttribute("download", "");
  return link;
}

function actionButton(label, onClick) {
  const button = el("button", "button subtle", label);
  button.type = "button";
  button.addEventListener("click", onClick);
  return button;
}

async function selectDocument(id, { fromEvent }) {
  const requestSeq = ++state.selectSeq;
  if (!fromEvent) {
    state.selectedId = id;
    state.selectedVersion = null;
    renderList();
  }
  let response;
  try {
    response = await requestJson(
      `/presentation/api/documents/${encodeURIComponent(id)}`,
    );
  } catch {
    return;
  }
  if (requestSeq !== state.selectSeq) return;
  if (!response.ok) {
    if (state.selectedId === id) {
      clearViewer();
    }
    return;
  }
  const payload = await response.json();
  if (requestSeq !== state.selectSeq) return;
  if (
    fromEvent &&
    !state.followLatest &&
    state.selectedId &&
    state.selectedId !== id
  ) {
    return;
  }
  state.selectedId = payload.id;
  state.selectedVersion = payload.version;
  renderList();
  renderDocument(payload);
}

function renderDocument(doc) {
  els["empty-viewer"].hidden = true;
  els["document-view"].hidden = false;
  els["document-title"].textContent = doc.title;

  const meta = els["document-meta"];
  meta.replaceChildren();
  meta.append(
    el("span", "badge", kindLabel(doc.kind)),
    el("span", "badge", `v${doc.version}`),
    el("span", "", formatTime(doc.updated_at)),
  );
  if (doc.origin) meta.append(el("span", "", originLabel(doc.origin)));
  if (doc.byte_len !== undefined && doc.byte_len !== null) {
    meta.append(el("span", "", formatBytes(doc.byte_len)));
  }
  if (doc.task_label) meta.append(el("span", "", doc.task_label));

  const actions = els["document-actions"];
  actions.replaceChildren();
  const content = els["document-content"];
  content.replaceChildren();

  if (doc.kind === "text") {
    const pre = el("pre", "text-content", doc.text ?? "");
    content.append(pre);
    actions.append(
      actionLink("Abrir en pestaña", `${doc.embed_url}?v=${doc.version}`),
    );
  } else if (doc.kind === "markdown" || doc.kind === "html") {
    const frame = el("iframe", "embed-frame");
    frame.setAttribute("sandbox", "");
    frame.setAttribute("referrerpolicy", "no-referrer");
    frame.title = doc.title;
    frame.src = `${doc.embed_url}?v=${doc.version}`;
    content.append(frame);
    actions.append(
      actionLink("Abrir en pestaña", `${doc.embed_url}?v=${doc.version}`),
    );
  } else if (doc.kind === "link") {
    const note = el(
      "p",
      "source-note",
      "Este contenido es una página externa. Puedes abrirla en una pestaña nueva o intentar previsualizarla aquí; algunos sitios bloquean la incrustación.",
    );
    content.append(note);
    actions.append(actionLink("Abrir enlace", doc.url));
    actions.append(
      actionButton("Previsualizar", () => {
        if (content.querySelector(".link-preview")) return;
        const frame = el("iframe", "embed-frame link-preview");
        frame.setAttribute("sandbox", "");
        frame.setAttribute("referrerpolicy", "no-referrer");
        frame.title = doc.title;
        frame.src = doc.url;
        content.append(frame);
      }),
    );
  } else if (doc.kind === "blob") {
    const mime = (doc.mime_type || "").toLowerCase();
    const url = `${doc.content_url}?v=${doc.version}`;
    if (mime.startsWith("image/")) {
      const image = el("img", "media-image");
      image.src = url;
      image.alt = doc.title;
      content.append(image);
    } else if (mime.startsWith("audio/")) {
      const audio = el("audio", "media-audio");
      audio.controls = true;
      audio.preload = "metadata";
      audio.src = url;
      content.append(audio);
    } else if (mime.startsWith("video/")) {
      const video = el("video", "media-video");
      video.controls = true;
      video.preload = "metadata";
      video.src = url;
      content.append(video);
    } else if (mime === "application/pdf") {
      const frame = el("iframe", "embed-frame");
      frame.title = doc.title;
      frame.src = url;
      content.append(frame);
      actions.append(actionLink("Abrir PDF", url));
    } else {
      content.append(
        el(
          "p",
          "source-note",
          "Este formato no tiene previsualización nativa segura. Descárgalo para abrirlo con una aplicación local.",
        ),
      );
    }
    actions.append(actionLink("Descargar", url, { download: true, newTab: false }));
  } else {
    content.append(
      el("p", "source-note", "Tipo de contenido no reconocido. No se mostrará."),
    );
  }
}

function bindEvents() {
  els["login-form"].addEventListener("submit", login);
  els.logout.addEventListener("click", () => void logout());
  els["follow-latest"].addEventListener("change", (event) => {
    state.followLatest = event.target.checked;
    if (state.followLatest) {
      const newest = newestDocument();
      if (newest) void selectDocument(newest.id, { fromEvent: true });
    }
  });
}

document.addEventListener("DOMContentLoaded", () => {
  cacheElements();
  bindEvents();
  void checkExistingSession();
});
