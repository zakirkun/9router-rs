import tailwindcss from '@tailwindcss/vite';
import { sveltekit } from '@sveltejs/kit/vite';
import { defineConfig } from 'vite';
import { fileURLToPath } from 'node:url';

const lib = (p) => fileURLToPath(new URL(`./src/lib/${p}`, import.meta.url));

export default defineConfig({
	plugins: [tailwindcss(), sveltekit()],
	resolve: {
		alias: [
			{ find: /^open-sse\//, replacement: lib('open-sse/') },
			{ find: /^(\.\.\/)+src\/mitm\//, replacement: lib('mitm/') },
			{ find: /^zustand\/middleware$/, replacement: lib('shims/zustand-middleware.js') },
			{ find: /^zustand$/, replacement: lib('shims/zustand.js') },
			{ find: /^os$/, replacement: lib('shims/os.js') },
			{ find: /^uuid$/, replacement: lib('shims/uuid.js') }
		]
	},
	server: {
		proxy: {
			'/api': 'http://127.0.0.1:20128',
			'/v1': 'http://127.0.0.1:20128',
			'/v1beta': 'http://127.0.0.1:20128'
		}
	}
});
