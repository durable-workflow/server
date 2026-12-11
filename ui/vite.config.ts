import { fileURLToPath, URL } from 'node:url';
import vue from '@vitejs/plugin-vue';
import { defineConfig } from 'vitest/config';
import { waterlineDevServer } from './dev/server.ts';

// The build uses relative asset URLs (`base: './'`) so one build works under
// any base path. The Server writes the real base into index.html; see README.
export default defineConfig(({ command }) => {
  const basePath = `/${(process.env.DW_WATERLINE_PATH ?? '/waterline').split('/').filter(Boolean).join('/')}/`;

  return {
    base: command === 'build' ? './' : basePath,
    plugins: [
      vue(),
      waterlineDevServer({
        basePath,
        serverUrl: process.env.DW_SERVER_URL ?? 'http://127.0.0.1:8080',
        devToken: process.env.DW_WATERLINE_DEV_TOKEN,
      }),
    ],
    resolve: {
      alias: { '@': fileURLToPath(new URL('./src', import.meta.url)) },
    },
    define: {
      __VUE_OPTIONS_API__: false,
      __VUE_PROD_DEVTOOLS__: false,
      __VUE_PROD_HYDRATION_MISMATCH_DETAILS__: false,
    },
    build: {
      outDir: 'dist',
      emptyOutDir: true,
      target: 'es2022',
      sourcemap: false,
      // No data: URIs or inlined assets; every asset is a 'self' file.
      assetsInlineLimit: 0,
      modulePreload: { polyfill: false },
      reportCompressedSize: true,
    },
    test: {
      environment: 'jsdom',
      include: ['tests/**/*.test.ts'],
      setupFiles: ['tests/setup.ts'],
      restoreMocks: true,
    },
  };
});
