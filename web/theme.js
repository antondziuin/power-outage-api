/* Застосувати збережену тему до завантаження CSS, без інлайн-скриптів. */
"use strict";

try {
  const theme = localStorage.getItem("power_theme");
  if (theme === "light" || theme === "dark") document.documentElement.dataset.theme = theme;
} catch { /* Сховище може бути недоступне у приватному режимі або для локального файла. */ }
