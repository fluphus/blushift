import { useLayoutEffect, useState } from "react";

export type Appearance = "system" | "light" | "dark";

const key = "blushift.appearance";

function readAppearance(): Appearance {
  try {
    const stored = localStorage.getItem(key);
    if (stored === "dark" || stored === "light") return stored;
  } catch {
    // 隐私模式下仍可在本次会话切换。
  }
  return "system";
}

export function useAppearance() {
  const [appearance, setAppearance] = useState(readAppearance);

  useLayoutEffect(() => {
    const root = document.documentElement;
    const system = window.matchMedia("(prefers-color-scheme: dark)");
    const apply = () => {
      const theme = appearance === "system" ? (system.matches ? "dark" : "light") : appearance;
      root.dataset.theme = theme;
      root.style.colorScheme = theme;
    };
    apply();
    if (appearance !== "system") return;
    system.addEventListener("change", apply);
    return () => system.removeEventListener("change", apply);
  }, [appearance]);

  function choose(value: Appearance) {
    setAppearance(value);
    try {
      if (value === "system") localStorage.removeItem(key);
      else localStorage.setItem(key, value);
    } catch {
      // 保留当前窗口的选择。
    }
  }

  return [appearance, choose] as const;
}
