# jackdaw web UI

A SvelteKit app over the jackdaw server's JSON API. It shows runs by state as they change, what each run did step by
step, and the workflows and workers, and it can start, signal, cancel and delete runs.

```sh
npm ci
npm run build   # writes ../jackdaw/ui-dist, which the `ui` feature of the jackdaw crate embeds
npm run dev     # live reload, against a server at 127.0.0.1:8080 (or JACKDAW_SERVER)
npm run check   # types
npm test        # unit tests
npm run test:e2e   # build, then browser tests (once: npx playwright install chromium)
```

The end-to-end tests in `e2e/` drive the built UI with Playwright against
`jackdaw-operator/examples/e2e_server.rs`: the real server over an in-memory store, with a worker whose workflows reach
every state. Playwright starts it with `cargo run`, on port 18099 (`E2E_ADDRESS` to change it).

**Build the UI before the server** (`mise run web` from the repository root). A server built without `ui-dist` serves a
page that says so. CI and the release workflow build it before packaging the crate, and `mise run publish-dry-run` and
`mise run publish-crate` do the same.

Serve it from your own program with `jackdaw::server::router(control).merge(jackdaw::server::ui())`; `jackdaw-operator`
does. It must be at the root of its host, and it has the same lack of authentication as the API.

The design follows [neubrutalism](https://neubrutalism.com/): thick black borders, hard shadows, square corners and flat
red, purple and black. Every state also has a word and a mark, so colour is never the only cue.
