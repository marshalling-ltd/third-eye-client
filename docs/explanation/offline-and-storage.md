# Working offline and what is stored

The app is designed for use at sea, where the internet may not be available. The ROV link is local, so video, telemetry and capture never need internet. Only a few features reach out to the network.

## What needs internet

| Feature | Service |
|---|---|
| Map tiles | OpenStreetMap |
| Update check | GitHub releases |
| Sign-in, devices, nearby search | The third-eye backend |
| Location fallback on Linux | An IP geolocation service |

## Staying signed in

Signing in gives the app a short-lived access token and a refresh cookie, both kept in the local database, so a restart does not sign you out. The app refreshes the token before it expires and every 15 minutes while you are signed in. It signs you out only when the server **rejects** a refresh. If the network is simply unreachable, an error is shown, the session is kept and the last known devices are still used. If the server answers but refuses a request or has a problem of its own, the message says so, and you stay signed in.

## Map tiles

Tiles you have viewed are cached in the local database. In **Profile** → **Offline map tiles** you can choose to use saved tiles and set a size limit (default 1 GB). The least recently used tiles are deleted first when the cache is over the limit.

## Map resources

What the map found from the server (areas and points of interest, Magnetograph analyses, satellite images of areas, and fires) is saved as well. When the app starts, the saved copy shows straight away. Without a connection it stays on the map, and the label in the bottom-left corner says how old it is, for example "server unreachable, showing 40 saved resource(s) from 3h ago". Each search that succeeds replaces what was saved for the area it covered, so a fire the server no longer reports there disappears. A fire also disappears 24 hours after the satellite detected it, from the map and the saved copy, wherever it is and even without a connection: a detection that hasn't been reported again within a day is no longer shown as burning. Areas of interest you open are saved too, with all their snapshots and charts. Signing out deletes the saved copy, because it belongs to your account.

## The local database

Everything lives in one SQLite file in the operating system's data directory: settings, the signed-in session, the cached device list, the mirror of the ROV's file list with download state and capture metadata, the tile cache, the saved map resources, and a durable queue for server writes that retries with exponential backoff (up to 5 minutes). No feature adds to that queue yet; it is in place for writes that must survive a restart.

## Related

- [Architecture](../reference/architecture.md) for the table list
