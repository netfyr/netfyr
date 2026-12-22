"use strict";

const data = JSON.parse(document.getElementById("graph-data").textContent);
const viewport = document.getElementById("viewport");
const svg = viewport.querySelector("svg");
const minimap = document.getElementById("minimap");
const map = document.getElementById("map");
const canvas = map.querySelector("canvas");
const context = canvas.getContext("2d");
const frame = document.getElementById("map-frame");
const nativeWidth = svg.width.baseVal.value;
const mode = document.getElementById("mode");
const status = document.getElementById("status");
const startInput = document.getElementById("start");
const endInput = document.getElementById("end");
const destination = document.getElementById("destination");
const pathFilter = document.getElementById("path-filter");
const dependenciesOnly = document.getElementById("dependencies-only");
const choices = document.getElementById("nodes");
const nodes = new Map();
const names = new Map();
const labelCounts = new Map();
const defaultMinZoom = .25;
let source = null;
let target = null;
let marked = [];
let zoom = 1;
let minZoom = defaultMinZoom;
let drag = null;
let panned = false;
let mappedSelection = null;

for (const node of data.nodes) {
  labelCounts.set(node.label, (labelCounts.get(node.label) || 0) + 1);
}

const options = document.createDocumentFragment();
for (const node of data.nodes.sort((a, b) => a.label.localeCompare(b.label))) {
  let name = node.label;
  if (labelCounts.get(name) > 1) {
    do {
      name += " [node " + node.id + "]";
    } while (labelCounts.has(name));
  }
  const option = document.createElement("option");
  option.value = name;
  options.append(option);
  names.set(name, node.id);
  const element = document.getElementById("node-" + node.id);
  element.querySelector("title").textContent = name;
  nodes.set(node.id, { ...node, name, element, incident: [], outgoing: [] });
}
choices.append(options);

const edges = data.edges.map((edge, index) => {
  const link = { ...edge, element: document.getElementById("edge-" + index) };
  const from = nodes.get(link.source);
  link.element.querySelector("title").textContent = from.name + " " + link.kind + " " + nodes.get(link.target).name;
  from.incident.push(link);
  if (link.target !== link.source) nodes.get(link.target).incident.push(link);
  from.outgoing.push(link);
  return link;
});
const hasOwnership = edges.some(edge => edge.kind === "owns");

function shortestPath(from, to, onlyUses) {
  const previous = new Map([[from, null]]);
  const queue = [from];
  for (let index = 0; index < queue.length && !previous.has(to); index += 1) {
    for (const edge of nodes.get(queue[index]).outgoing) {
      if ((onlyUses && edge.kind !== "uses") || previous.has(edge.target)) continue;
      previous.set(edge.target, edge);
      queue.push(edge.target);
    }
  }
  if (!previous.has(to)) return null;
  const path = [];
  for (let step = previous.get(to); step; step = previous.get(step.source)) {
    path.push(step);
  }
  return path.reverse();
}

function highlight() {
  for (const element of marked) element.classList.remove("highlighted", "anchor");
  marked = [];
  svg.classList.toggle("inspecting", source !== null);
  if (source === null) {
    status.textContent = nodes.size ? "Search for a node or select it in the diagram." : "This graph has no nodes.";
    updateMinimap();
    return;
  }

  const node = nodes.get(source);
  const selected = new Set([source]);
  let links = node.incident;
  if (mode.value === "module") {
    for (const item of nodes.values()) {
      if (item.module === node.module) selected.add(item.id);
    }
    links = edges.filter(edge => selected.has(edge.source) && selected.has(edge.target));
    status.textContent = node.module + " (" + selected.size + (selected.size === 1 ? " node)" : " nodes)");
  } else if (mode.value === "path") {
    const onlyUses = dependenciesOnly.checked;
    const path = target === null ? null : shortestPath(source, target, onlyUses);
    links = path || [];
    if (target === null) {
      status.textContent = "Choose a destination for " + node.name + ".";
    } else {
      selected.add(target);
      const destinationName = nodes.get(target).name;
      if (path === null) {
        const description = onlyUses || !hasOwnership ? "dependency path" : "path";
        status.textContent = "No directed " + description + " from " + node.name + " to " + destinationName + ".";
      } else if (path.length > 4) {
        status.textContent = node.name + " → " + destinationName + " (" + path.length + " edges)";
      } else {
        const showKinds = path.some(edge => edge.kind === "owns");
        const steps = path.map(edge => (showKinds ? " [" + edge.kind + "]" : "") + " → "
          + nodes.get(edge.target).name);
        status.textContent = node.name + steps.join("");
      }
    }
  }

  for (const edge of links) {
    selected.add(edge.source);
    selected.add(edge.target);
    marked.push(edge.element);
  }
  if (mode.value === "connections") {
    const neighbors = selected.size - 1;
    status.textContent = node.name + " (" + neighbors + (neighbors === 1 ? " neighbor, " : " neighbors, ")
      + links.length + (links.length === 1 ? " edge)" : " edges)");
  }
  for (const id of selected) marked.push(nodes.get(id).element);
  for (const element of marked) element.classList.add("highlighted");
  node.element.classList.add("anchor");
  if (mode.value === "path" && target !== null) nodes.get(target).element.classList.add("anchor");
  frameSelection();
  updateMinimap();
}

// Reuse Graphviz's curves and node boxes without duplicating labels or SVG IDs.
// Only the frame moves during a pan or zoom.
function drawMap(drawing) {
  const colors = getComputedStyle(map);
  const accent = colors.getPropertyValue("--accent");
  // Bound the bitmap even for a single long row or column of nodes.
  const ratio = Math.max(.2, Math.min(1.5, drawing.height / drawing.width));
  canvas.height = Math.round(canvas.width * ratio);
  context.scale(canvas.width / drawing.width, canvas.height / drawing.height);
  const matrix = svg.querySelector("g.graph").getCTM();
  context.transform(matrix.a, matrix.b, matrix.c, matrix.d, matrix.e, matrix.f);
  const unit = Math.min(drawing.width / canvas.width, drawing.height / canvas.height) / matrix.a;
  for (const edge of edges) {
    const active = edge.element.classList.contains("highlighted");
    context.lineWidth = (active ? 2 : 1) * unit;
    context.strokeStyle = active ? accent : "#7296b666";
    context.stroke(new Path2D(edge.element.querySelector("path").getAttribute("d")));
  }
  for (const { element } of nodes.values()) {
    const box = element.querySelector("polygon").getBBox();
    const active = element.classList.contains("highlighted");
    context.fillStyle = active ? accent : colors.color;
    context.globalAlpha = active ? 1 : .62;
    context.fillRect(box.x, box.y, box.width, box.height);
  }
  mappedSelection = marked;
}

// Pick a corner once per selection so the map stays still while dragging.
function placeMap() {
  const area = viewport.getBoundingClientRect();
  const margin = parseFloat(getComputedStyle(minimap).margin);
  const width = minimap.offsetWidth + margin;
  const height = minimap.offsetHeight + margin;
  const boxes = marked.map(element => element.getBoundingClientRect());
  let fewest = Infinity;
  for (const row of ["end", "start"]) {
    for (const column of ["end", "start"]) {
      const hits = boxes.filter(box =>
        (row === "end" ? box.bottom > area.bottom - height : box.top < area.top + height) &&
        (column === "end" ? box.right > area.right - width : box.left < area.left + width));
      if (hits.length < fewest) {
        minimap.style.placeSelf = row + " " + column;
        fewest = hits.length;
      }
      if (!fewest) return;
    }
  }
}

function updateMinimap() {
  const drawing = svg.getBoundingClientRect();
  const width = viewport.clientWidth;
  const height = viewport.clientHeight;
  // A wrapped toolbar can leave too little room for the map and its disclosure.
  minimap.hidden = !context || !nodes.size || !width || height < 120 ||
    (drawing.width <= width + .5 && drawing.height <= height + .5);
  if (minimap.hidden || !minimap.open) return;
  minimap.style.setProperty("--map-height", height / 3 + "px");
  if (mappedSelection !== marked) {
    drawMap(drawing);
    placeMap();
  }
  frame.style.width = Math.min(1, width / drawing.width) * 100 + "%";
  frame.style.height = Math.min(1, height / drawing.height) * 100 + "%";
  frame.style.left = viewport.scrollLeft / drawing.width * 100 + "%";
  frame.style.top = viewport.scrollTop / drawing.height * 100 + "%";
}

const resize = new ResizeObserver(updateMinimap);
resize.observe(viewport);
resize.observe(svg);
viewport.addEventListener("scroll", updateMinimap);
minimap.addEventListener("toggle", updateMinimap);
matchMedia("(prefers-color-scheme: dark)").addEventListener("change", () => {
  mappedSelection = null;
  updateMinimap();
});

let grip = null;
function panFromMap(event) {
  const bounds = canvas.getBoundingClientRect();
  const x = (event.clientX - bounds.left - grip.x) / bounds.width;
  const y = (event.clientY - bounds.top - grip.y) / bounds.height;
  viewport.scrollTo(x * svg.clientWidth - viewport.clientWidth / 2,
                    y * svg.clientHeight - viewport.clientHeight / 2);
}

map.addEventListener("pointerdown", event => {
  if (!event.isPrimary || event.button !== 0) return;
  map.setPointerCapture(event.pointerId);
  const box = frame.getBoundingClientRect();
  grip = event.target === frame
    ? { x: event.clientX - box.left - box.width / 2, y: event.clientY - box.top - box.height / 2 }
    : { x: 0, y: 0 };
  panFromMap(event);
});
map.addEventListener("pointermove", event => {
  if (event.isPrimary && grip && map.hasPointerCapture(event.pointerId)) panFromMap(event);
});
map.addEventListener("lostpointercapture", () => { grip = null; });
map.addEventListener("keydown", event => {
  if (event.altKey || event.ctrlKey || event.metaKey) return;
  const x = Number(event.key === "ArrowRight") - Number(event.key === "ArrowLeft");
  const y = Number(event.key === "ArrowDown") - Number(event.key === "ArrowUp");
  if (!x && !y) return;
  event.preventDefault();
  viewport.scrollBy(x * viewport.clientWidth / 2, y * viewport.clientHeight / 2);
});

function applyZoom(next) {
  zoom = next;
  svg.style.width = zoom * 100 + "%";
}

function setZoom(next) {
  const x = (viewport.scrollLeft + viewport.clientWidth / 2) / svg.clientWidth;
  const y = (viewport.scrollTop + viewport.clientHeight / 2) / svg.clientHeight;
  applyZoom(Math.min(Math.max(8, nativeWidth * 2 / viewport.clientWidth), Math.max(minZoom, next)));
  viewport.scrollTo(x * svg.clientWidth - viewport.clientWidth / 2, y * svg.clientHeight - viewport.clientHeight / 2);
}

function frameSelection() {
  const width = viewport.clientWidth;
  const height = viewport.clientHeight;
  if (!marked.length || !width || !height) return;

  let left = Infinity;
  let top = Infinity;
  let right = -Infinity;
  let bottom = -Infinity;
  for (const element of marked) {
    const rect = element.getBoundingClientRect();
    left = Math.min(left, rect.left);
    top = Math.min(top, rect.top);
    right = Math.max(right, rect.right);
    bottom = Math.max(bottom, rect.bottom);
  }

  const drawing = svg.getBoundingClientRect();
  const centerX = ((left + right) / 2 - drawing.left) / drawing.width;
  const centerY = ((top + bottom) / 2 - drawing.top) / drawing.height;
  const padding = Math.min(24, width / 4, height / 4);
  const scale = Math.min((width - 2 * padding) / Math.max(1, right - left),
                         (height - 2 * padding) / Math.max(1, bottom - top));
  const next = Math.min(zoom * scale, Math.max(1, nativeWidth / width));
  minZoom = Math.min(defaultMinZoom, next);
  applyZoom(next);

  const framed = svg.getBoundingClientRect();
  viewport.scrollTo(centerX * framed.width - viewport.clientWidth / 2,
                    centerY * framed.height - viewport.clientHeight / 2);
}

function selectNode(id, asTarget) {
  if (asTarget && source === null) {
    status.textContent = "Choose a starting node first.";
    return;
  }
  if (asTarget) {
    target = id;
    endInput.value = nodes.get(id).name;
    endInput.setCustomValidity("");
  } else {
    source = id;
    startInput.value = nodes.get(id).name;
    startInput.setCustomValidity("");
  }
  highlight();
}

function bindSearch(form, input, asTarget) {
  input.addEventListener("input", () => input.setCustomValidity(""));
  form.addEventListener("submit", event => {
    event.preventDefault();
    let id = names.get(input.value);
    if (id === undefined && input.value.trim()) {
      const search = input.value.trim().toLowerCase();
      const matches = [...names].filter(([name]) => name.toLowerCase().includes(search));
      if (matches.length === 1) id = matches[0][1];
    }
    if (id === undefined) {
      input.setCustomValidity("Choose a node from the matching names.");
      input.reportValidity();
      return;
    }
    selectNode(id, asTarget);
  });
}

bindSearch(document.getElementById("find"), startInput, false);
bindSearch(destination, endInput, true);
mode.addEventListener("change", () => {
  destination.hidden = mode.value !== "path";
  pathFilter.hidden = destination.hidden || !hasOwnership;
  document.getElementById("start-label").textContent = destination.hidden ? "Find node" : "From node";
  highlight();
});
dependenciesOnly.addEventListener("change", highlight);

function fitWidth() {
  applyZoom(1);
  viewport.scrollTo(0, 0);
}

function clearSelection() {
  source = null;
  target = null;
  for (const input of [startInput, endInput]) {
    input.value = "";
    input.setCustomValidity("");
  }
  highlight();
}

document.getElementById("zoom-in").addEventListener("click", () => setZoom(zoom * 1.25));
document.getElementById("zoom-out").addEventListener("click", () => setZoom(zoom / 1.25));
document.getElementById("fit").addEventListener("click", fitWidth);
document.getElementById("clear").addEventListener("click", clearSelection);

viewport.addEventListener("click", event => {
  if (panned) return;
  const group = event.target.closest("g.node");
  if (group) {
    selectNode(Number(group.id.slice("node-".length)), mode.value === "path" && source !== null);
  } else if (!event.target.closest("g.edge")) {
    minZoom = defaultMinZoom;
    fitWidth();
    clearSelection();
  }
});

viewport.addEventListener("pointerdown", event => {
  // A click can follow lostpointercapture even after a drag.
  panned = false;
  if (event.pointerType !== "mouse" || event.button !== 0 || event.target.closest("g.node")) return;
  drag = { x: event.clientX, y: event.clientY, left: viewport.scrollLeft, top: viewport.scrollTop };
  event.target.setPointerCapture(event.pointerId);
  viewport.classList.add("dragging");
});
viewport.addEventListener("pointermove", event => {
  if (!drag) return;
  const dx = drag.x - event.clientX;
  const dy = drag.y - event.clientY;
  if (!panned && Math.hypot(dx, dy) < 4) return;
  panned = true;
  viewport.scrollTo(drag.left + dx, drag.top + dy);
});
viewport.addEventListener("lostpointercapture", () => {
  drag = null;
  viewport.classList.remove("dragging");
});

document.getElementById("toolbar").hidden = false;
highlight();
