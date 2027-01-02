import { defineConfig } from 'vitest/config';
import react from '@vitejs/plugin-react';
import { viteCommonjs } from '@originjs/vite-plugin-commonjs';

export default defineConfig({
  plugins: [react(), viteCommonjs()],
  optimizeDeps: {
    exclude: ['@cornerstonejs/dicom-image-loader'],
    include: ['dicom-parser'],
  },
  worker: {
    format: 'es',
  },
  build: {
    // Lazy-loaded Cornerstone3D WebGL / VTK.js immutable vendor chunks exceed 500 kB.
    chunkSizeWarningLimit: 950,
    rollupOptions: {
      output: {
        manualChunks(id) {
          // Keep Vite's dynamic-import preload helper out of lazy vendor chunks
          // so index.html does not modulepreload Cornerstone3D or VTK.js up front.
          if (id.includes('vite/preload-helper')) {
            return 'vendor-preload';
          }
          if (!id.includes('node_modules')) {
            return undefined;
          }
          if (
            id.includes('/node_modules/react/') ||
            id.includes('/node_modules/react-dom/') ||
            id.includes('/node_modules/scheduler/')
          ) {
            return 'vendor-react';
          }
          if (id.includes('/node_modules/@kitware/vtk.js/')) {
            return 'vendor-vtk';
          }
          if (id.includes('/node_modules/@cornerstonejs/tools/')) {
            return 'vendor-cornerstone-tools';
          }
          if (
            id.includes('/node_modules/@cornerstonejs/core/') ||
            id.includes('/node_modules/@cornerstonejs/dicom-image-loader/') ||
            id.includes('/node_modules/@cornerstonejs/codec-') ||
            id.includes('/node_modules/dicom-parser/')
          ) {
            return 'vendor-cornerstone-core';
          }
          return undefined;
        },
      },
    },
  },
  server: {
    port: 5173,
    headers: {
      'Cross-Origin-Opener-Policy': 'same-origin',
      'Cross-Origin-Embedder-Policy': 'require-corp',
      'Cross-Origin-Resource-Policy': 'same-origin',
    },
    proxy: {
      '/api': 'http://127.0.0.1:8090',
      '/dicomweb': 'http://127.0.0.1:8090',
      '/healthz': 'http://127.0.0.1:8090',
    },
  },
  preview: {
    port: 5273,
    strictPort: true,
    headers: {
      'Cross-Origin-Opener-Policy': 'same-origin',
      'Cross-Origin-Embedder-Policy': 'require-corp',
      'Cross-Origin-Resource-Policy': 'same-origin',
    },
  },
  test: {
    environment: 'jsdom',
    globals: true,
    exclude: ['**/node_modules/**', '**/dist/**', 'e2e/**'],
  },
});
