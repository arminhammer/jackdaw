import { defineConfig, devices } from '@playwright/test';

const address = process.env.E2E_ADDRESS ?? '127.0.0.1:18099';

// End-to-end tests of the UI as the server serves it: build the UI first (`npm run test:e2e` does), since the server
// embeds it when it is compiled.
export default defineConfig({
	testDir: 'e2e',
	// Not `*.test.ts`, which vitest runs.
	testMatch: '**/*.e2e.ts',
	fullyParallel: true,
	forbidOnly: !!process.env.CI,
	retries: process.env.CI ? 1 : 0,
	reporter: process.env.CI ? [['github'], ['html', { open: 'never' }]] : 'list',
	use: {
		baseURL: `http://${address}`,
		trace: 'retain-on-failure'
	},
	projects: [{ name: 'chromium', use: { ...devices['Desktop Chrome'] } }],
	webServer: {
		command: `cargo run -p jackdaw-operator --example e2e_server -- ${address}`,
		cwd: '..',
		url: `http://${address}/v1/runs`,
		// The first run compiles the server.
		timeout: 600_000,
		reuseExistingServer: false,
		stdout: 'ignore',
		stderr: 'pipe'
	}
});
