import tailwindcss from '@tailwindcss/vite';
import { sveltekit } from '@sveltejs/kit/vite';
import { defineConfig } from 'vite';

export default defineConfig({
	plugins: [tailwindcss(), sveltekit()],
	server: {
		proxy: {
			'/api': 'http://127.0.0.1:20128',
			'/v1': 'http://127.0.0.1:20128',
			'/v1beta': 'http://127.0.0.1:20128'
		}
	}
});
