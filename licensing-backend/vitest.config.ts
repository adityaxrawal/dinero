import { defineConfig } from 'vitest/config';

export default defineConfig({
  // Prevent Vite from walking up to the frontend's postcss.config.js
  // (which requires tailwindcss, not installed in licensing-backend CI).
  css: {
    postcss: {
      plugins: [],
    },
  },
});
