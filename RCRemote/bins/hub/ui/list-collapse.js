const visibleCount = 5;

export function createListCollapse(list, button) {
  let expanded = false;
  button.setAttribute("aria-controls", list.id);

  function update() {
    const remaining = Math.max(0, list.children.length - visibleCount);
    const showingAll = expanded && remaining > 0;
    button.hidden = remaining === 0;
    button.setAttribute("aria-expanded", String(showingAll));
    const label = showingAll ? "收起" : `展开其余 ${remaining} 项`;
    button.textContent = label;
    const name = list.getAttribute("aria-label") || button.dataset.listName;
    if (name) button.setAttribute("aria-label", `${label} · ${name}`);
    for (const [index, row] of Array.from(list.children).entries()) {
      const hide = !showingAll && index >= visibleCount;
      if (hide && !row.hidden && row.contains(list.ownerDocument.activeElement)) button.focus();
      row.hidden = hide;
    }
  }

  button.addEventListener("click", () => {
    if (button.hidden) return;
    expanded = !expanded;
    update();
  });
  update();
  return {
    update,
    reset() {
      expanded = false;
      update();
    },
  };
}
