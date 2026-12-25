import { defineConfig } from 'vite';
import react from '@vitejs/plugin-react';

export default defineConfig({
  plugins: [react()],
  server: {
    port: 5173,
    // 前端不直接连 7717：走代理，这样生产环境把 dist 挂到同一个进程时行为一致
    proxy: {
      '/api': 'http://127.0.0.1:7717',
      '/ws': { target: 'ws://127.0.0.1:7717', ws: true },
    },
  },
});
