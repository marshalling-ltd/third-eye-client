# The app at a glance

The app has three main screens, Live Stream, Map and Media, plus Profile and Settings. Open any of them from the grid menu in the top right corner. The round button next to it shows your initial and opens Profile.

Every screen comes in a light and a dark theme. Pick one in **Settings → Appearance**.

## Live Stream

=== "Light"

    ![Live Stream, light theme](../assets/screenshots/app_stream_1_light.png)

=== "Dark"

    ![Live Stream, dark theme](../assets/screenshots/app_stream_1.png)

The live camera from the ROV fills the window.

- **Top left**: the active device, a red **LIVE** badge while video is playing, and **Recalibrate ROV network** if the app has lost the ROV. See [Connect to the ROV](connect.md).
- **Top right**: **DATA** and **GPS** lights. Green means telemetry from the ROV and position from the surface GPS are coming in.
- **Right edge**: the capture button for photos and videos. See [Video and photos](video-and-capture.md).
- **Bottom**: depth, water temperature, heading, attitude (pitch and roll), position and battery.

## Map

=== "Light"

    ![Map, light theme](../assets/screenshots/map_1_light.png)

=== "Dark"

    ![Map, dark theme](../assets/screenshots/map_1.png)

The map shows where you are, using a GPS at the surface. Until there is a position, and while you are signed in, it opens on your own areas and points of interest instead, so you start where your work is. Once you move the map yourself it stays where you put it.

- **Top left**: the GPS source and how old the last fix is. Click it to open **Settings → GPS**.
- **Areas of interest**, below it: the list of your areas. Type to filter by name; click one to move the map there and open its panel. The server lets only admins list all their areas, so other users see the ones the map has found so far. The list is saved, so it also opens offline and then says how old it is.
- **Draw area**, beside it (admins only): draws a new area of interest, see [below](#drawing-an-area-of-interest).
- **Marker**: your position, with its coordinates underneath.
- **Bottom right**: zoom in, zoom out, and centre on your position. The corner also shows how much map is saved for offline use.
- **Bottom left**: the scale, and above it what was found around the area you are looking at.

While you are signed in, the map also shows what the third-eye server knows about the area in view: areas of interest (with their latest satellite image), points of interest, Magnetograph analyses, and active fires detected by satellite in the last 24 hours (NASA FIRMS). Only fires that two satellites saw within an hour of each other are shown, so a single unconfirmed detection is left out. A search runs shortly after you stop panning or zooming, and again every minute. Zoomed out to a view wider than about 4,000 km, the map shows the fires of the whole world, counted by region. Closer in, it shows single fires, at most 5,000 at a time, newest first. When an area has more, the label says so: zoom in to see them all. Fires close together on the screen share one flame with their number; tap it for the time of the newest, or zoom in to split it up. The count is of satellite detections: one large fire, or one seen by several satellites, counts more than once. Results are saved, so they also show offline; see [Working offline](../explanation/offline-and-storage.md).

Zoomed out, an area of interest is marked with a red badge, like the fire and Magnetograph icons. Closer in, its outline and image take over. Click an area of interest to open its panel on the right; the map zooms to show the whole area beside the panel:

- **View** switches the layer drawn over the area: **Photo** (the satellite image; **Radar** for Sentinel-1, a grey picture that clouds don't hide), **Water pollution**, **Algae**, **Cloudy water**, **Organic matter**, **Vegetation** or **Objects on water**, whichever the analysis produced. The colour legend of the layer is shown on the map, beside the panel.
- The arrows and the **Snapshot** list choose which satellite pass to show, newest first, with how much of it was clear of cloud (**Visibility**). Times are in this computer's time zone, as on the web, with the zone shown (for example `11:48 CEST`); if the computer's zone can't be found, they are in UTC.
- The charts show each value's average over the area for every snapshot. Snapshots are placed by their date, with a dot for each measurement; the line goes on over snapshots without a value. The short name beside a chart's title (such as CHL) is the one used by the analysis. The values are estimated from satellite images and are not a laboratory measurement. Each chart's height follows the layer's colour legend, so a high point means the same as a warm colour on the map. Water pollution is shown as its classes P1 to P5, one band each. The other charts are marked with the legend's ticks (for example 0, 2, 4, 6, 8, 12) at equal steps, as on the legend, or with four even steps when the area has no usable scale of its own. Click a chart to jump to the snapshot at that date; the dot marks the one shown.

Once an area is opened, all its snapshots are downloaded in the background and saved, so it can be browsed offline later. Close the panel with **✕**.

### Drawing an area of interest

1. Click **Draw area**. Choose **Corners** to place the corners one by one, or **Rectangle** to click two opposite corners. You can still drag and zoom the map. **Undo** or Backspace removes the last corner.
2. Click the first corner, press Enter or click **Finish** to close the outline. Drag a corner to move it. An outline may not cross itself. The area in km² is shown from the third corner on, and in the form.
3. Fill in the form: name, satellite source, imagery, which analyses to run (Sentinel-2: water and vegetation, Planet: water, Sentinel-1: vegetation, through clouds too), storage, how often to look for new images, and from which date (30 days back unless you change it). The sources (Sentinel Hub, Copernicus Data Space, which is free, or Planet) and storages are the ones set up on the web.
4. **Save** creates the area on the server and opens it. Its outline can't be changed afterwards.

**Close** or Esc leaves drawing and keeps the outline on this computer; **Continue drawing** picks it up again, also after a restart. That way you can draw offline and save once you are back online. **Discard** and signing out delete it.

How the position gets there is explained in [How position gets onto the map](../explanation/gps-and-position.md), and offline maps in [Working offline](../explanation/offline-and-storage.md).

## Profile

=== "Light"

    ![Editing a device in Profile, light theme](../assets/screenshots/devices_1_light.png)

=== "Dark"

    ![Editing a device in Profile, dark theme](../assets/screenshots/devices_1.png)

Profile holds what belongs to your account: **Server**, **Account** and **Devices**. Each device stores how to reach one ROV: its network address, video (RTSP) login, telemetry port, and capture options such as burst count and JPEG or PNG.

Buttons along the bottom save or discard changes, make the device the active one, or go straight to its live video. Devices are saved to the server and kept on your computer, so they still work offshore without internet. If you create or edit a device while signed out or offline, it is saved on your computer and marked **Pending upload**. The next time the device list refreshes while you are signed in and online, the change is sent to the server. If someone else changed the same device on the server in the meantime, the server's version is kept and the status line says so.

## Settings

Settings holds what belongs to this computer: **Appearance**, **GPS**, **Offline map tiles**, **Video and ROV**, and **Application updates**.
