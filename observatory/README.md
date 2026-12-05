# Observatory

Observatory is the Svelte web app for watching `qbt` computer-use sessions and managing [Control Tower](../control-tower/README.md) jobs.

- **Standalone mode** (`/`): Connects directly to one or more `qbt` WebSocket ports (such as `localhost:5678`) and displays each host's live screenshot, driver transcript, computer-user transcript, and computer actions.
- **Control Tower mode** (`/tower`): Built into a static bundle served by the `control-tower` binary (`ui_dir`) for submitting jobs, watching relayed worker streams, and downloading result archives.

## Development

```sh
bun install
bun run dev
```

## Build static assets for Control Tower

```sh
bun install --frozen-lockfile
bun run build:tower
```

The static build outputs to `observatory/build/`.
