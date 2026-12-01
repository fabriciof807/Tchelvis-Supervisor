import { test } from "node:test";
import assert from "node:assert/strict";
import CockpitMod from "../../assets/herdr-app/mods/tchelvis/main.js";

function makeMod() {
  const mod = new CockpitMod();
  mod.inspectorTab = "inspector";
  mod.usageOpen = false;
  mod.usageOnlyDrawer = false;
  mod.usageMenuOpen = false;
  mod.modelPickerOpen = false;
  mod.modelPickerOnlyDrawer = false;
  mod.modelListShowAll = false;
  mod.modelDeletePending = null;
  mod.fallbackModelsOpen = false;
  mod.editingField = null;
  mod.note = "";
  mod.clearField = () => {};
  mod.setEditingField = (v) => {
    mod.editingField = v;
  };
  mod.fetchSupervisorStatus = () => {};
  mod.fetchHomeSnapshot = () => {};
  mod.fetchSupervisorLog = () => {};
  mod.refreshInspector = () => {};
  mod.showInspectorPanel = () => {};
  mod.scrollChatToBottom = () => {};
  mod.focusField = () => {};
  mod.getMergedFleet = () => [{ address: "t1", status: "working" }];
  return mod;
}

const mockCx = { notify: () => {} };

test("openDrawerView clears modelPicker, usage overlays, and note when switching to chat", () => {
  const mod = makeMod();
  mod.modelPickerOpen = true;
  mod.modelPickerOnlyDrawer = true;
  mod.usageOpen = true;
  mod.usageOnlyDrawer = true;
  mod.note = "Modelo alterado";

  mod.openDrawerView(mockCx, "chat", false);

  assert.equal(mod.modelPickerOpen, false);
  assert.equal(mod.modelPickerOnlyDrawer, false);
  assert.equal(mod.usageOpen, false);
  assert.equal(mod.usageOnlyDrawer, false);
  assert.equal(mod.note, "");
  assert.equal(mod.inspectorTab, "chat");
});

test("selectLogAgent clears modelPicker, usage overlays, and note", () => {
  const mod = makeMod();
  mod.modelPickerOpen = true;
  mod.modelPickerOnlyDrawer = true;
  mod.usageOpen = true;
  mod.usageOnlyDrawer = true;
  mod.note = "Log limpo";

  mod.selectLogAgent(mockCx, "t1");

  assert.equal(mod.modelPickerOpen, false);
  assert.equal(mod.modelPickerOnlyDrawer, false);
  assert.equal(mod.usageOpen, false);
  assert.equal(mod.usageOnlyDrawer, false);
  assert.equal(mod.note, "");
  assert.equal(mod.inspectorTab, "inspector");
});
