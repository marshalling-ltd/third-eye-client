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

The map shows where you are, using a GPS at the surface.

- **Top left**: the GPS source and how old the last fix is. Click it to open **Settings → GPS**.
- **Marker**: your position, with its coordinates underneath.
- **Bottom right**: zoom in, zoom out, and centre on your position. The corner also shows how much map is saved for offline use.

How the position gets there is explained in [How position gets onto the map](../explanation/gps-and-position.md), and offline maps in [Working offline](../explanation/offline-and-storage.md).

## Profile

=== "Light"

    ![Editing a device in Profile, light theme](../assets/screenshots/devices_1_light.png)

=== "Dark"

    ![Editing a device in Profile, dark theme](../assets/screenshots/devices_1.png)

Profile holds what belongs to your account: **Server**, **Account** and **Devices**. Each device stores how to reach one ROV: its network address, video (RTSP) login, telemetry port, and capture options such as burst count and JPEG or PNG.

Buttons along the bottom save or discard changes, make the device the active one, or go straight to its live video. Devices are saved to the server and kept on your computer, so they still work offshore without internet.

## Settings

Settings holds what belongs to this computer: **Appearance**, **GPS**, **Offline map tiles**, **Video and ROV**, and **Application updates**.
