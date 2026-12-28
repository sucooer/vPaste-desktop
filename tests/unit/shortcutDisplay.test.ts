import { describe, expect, it } from "vitest";
import {
    formatShortcutLabel,
    getModifierDisplayLabel,
    isMouseShortcut,
    MOUSE_SHORTCUT_LABEL_KEYS,
    resolveMouseShortcutButton,
} from "../../src/shortcutDisplay";

describe("shortcut display labels", () => {
    it("shows the Windows key as Win on Windows", () => {
        expect(formatShortcutLabel("Command+Shift+V", false)).toBe("Win + Shift + V");
        expect(formatShortcutLabel("Meta+V", false)).toBe("Win + V");
        expect(formatShortcutLabel("Super+V", false)).toBe("Win + V");
        expect(getModifierDisplayLabel("cmd", false)).toBe("Win");
    });

    it("keeps Command on macOS", () => {
        expect(formatShortcutLabel("Command+Shift+V", true)).toBe("Command + Shift + V");
        expect(formatShortcutLabel("Super+V", true)).toBe("Command + V");
    });
});

describe("Windows-key shortcut labels", () => {
    it.each(["Command", "Meta", "Cmd", "Super", "Win", "Windows"])("shows the persisted %s alias as Win on Windows", modifier => {
        expect(formatShortcutLabel(`${modifier}+V`, false)).toBe("Win + V");
        expect(formatShortcutLabel(`${modifier}+V`, true)).toBe("Command + V");
    });
});

describe("mouse shortcut tokens", () => {
    it("resolves bare mouse tokens regardless of case and padding", () => {
        expect(resolveMouseShortcutButton("MouseMiddle")).toBe("MouseMiddle");
        expect(resolveMouseShortcutButton(" mouseback ")).toBe("MouseBack");
        expect(resolveMouseShortcutButton("MOUSEFORWARD")).toBe("MouseForward");
        for (const token of ["MouseMiddle", "MouseBack", "MouseForward"]) {
            expect(isMouseShortcut(token), token).toBe(true);
        }
    });

    it("rejects modifier joins, unknown buttons and empty values", () => {
        for (const rejected of ["Alt+MouseMiddle", "MouseMiddle+Alt", "Ctrl+MouseBack", "MouseLeft", "Mouse", "Mouse4", "", "   "]) {
            expect(resolveMouseShortcutButton(rejected), rejected).toBeNull();
            expect(isMouseShortcut(rejected), rejected).toBe(false);
        }
        expect(resolveMouseShortcutButton(undefined)).toBeNull();
        expect(resolveMouseShortcutButton(null)).toBeNull();
    });

    it("labels a mouse shortcut through the translator", () => {
        const translate = (key: string) => `t:${key}`;
        expect(formatShortcutLabel("MouseMiddle", false, translate)).toBe("t:settings.shortcuts.key.mouseMiddle");
        expect(formatShortcutLabel("MouseBack", true, translate)).toBe("t:settings.shortcuts.key.mouseBack");
        expect(formatShortcutLabel(" mouseforward ", false, translate)).toBe("t:settings.shortcuts.key.mouseForward");
    });

    it("falls back to the raw token without a translator", () => {
        expect(formatShortcutLabel("MouseMiddle", false)).toBe("MouseMiddle");
    });

    it("keeps keyboard labels untouched when a translator is supplied", () => {
        const translate = (key: string) => `t:${key}`;
        expect(formatShortcutLabel("Command+Shift+V", false, translate)).toBe("Win + Shift + V");
        expect(formatShortcutLabel("Alt+V", true, translate)).toBe("Option + V");
    });

    it("exposes one label key per bindable button", () => {
        expect(MOUSE_SHORTCUT_LABEL_KEYS).toEqual({
            MouseMiddle: "settings.shortcuts.key.mouseMiddle",
            MouseBack: "settings.shortcuts.key.mouseBack",
            MouseForward: "settings.shortcuts.key.mouseForward",
        });
    });
});
