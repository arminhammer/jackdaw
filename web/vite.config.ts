import adapter from '@sveltejs/adapter-static';
import { sveltekit } from '@sveltejs/kit/vite';
import { defineConfig } from 'vite';

// The built files go where the `jackdaw` crate embeds them from (feature `ui`).
const output = '../jackdaw/ui-dist';

export default defineConfig({
	plugins: [
		sveltekit({
			adapter: adapter({ pages: output, assets: output, fallback: 'index.html' }),
			// Pages live in the URL's fragment, so the server only has to serve files, wherever it mounts them.
			router: { type: 'hash' }
		})
	],
	server: {
		// `npm run dev` against a server on its default address.
		proxy: { '/v1': process.env.JACKDAW_SERVER ?? 'http://127.0.0.1:8080' }
	}
});
