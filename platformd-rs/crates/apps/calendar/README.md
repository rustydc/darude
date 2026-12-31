# Calendar

Launch **Calendar** from the app library. Each grain holds one shared calendar.
Choose **Share & access** in Darude to invite people or agents. Use separate
grains for calendars with different audiences.

| Permission | What the recipient can do |
| --- | --- |
| `busy` | See occupied times in the browser or via the API. Titles, notes, locations, IDs and events marked transparent are omitted. |
| `view` | See all events and details, export the calendar and connect a read-only CalDAV client. |
| `edit` | Also add, edit, import and delete events across the calendar. |

## Scheduling

Click a day or drag across days to create an all-day event. Pick a time slot
in week or day view for a timed event. **New event** works in every view.
On phones the calendar opens to **Agenda**. Scroll back for earlier events.

- The editor shows the last included day for all-day events. The API and
  iCalendar use an exclusive end. An event on June 8 alone ends on June 9.
- Timed events use an IANA zone and display in the viewer's local time.
  The editor uses the event's original zone. Dates without times stay on
  the same calendar days in every zone.
- Choose daily, weekdays, weekly, monthly or yearly repeats, optionally
  with a count. Editing or deleting a repeat in the browser or agent API
  applies to the series. Use a CalDAV client to move or skip one instance.
- Other open calendars refresh automatically. If someone else changed
  the same event, reopen it to see their changes before editing again.

## Moving events and connecting devices

**Sync & import** exports the calendar as an ICS file. Editors can import
one VCALENDAR containing VEVENTs up to 4 MiB. Existing UIDs are skipped.
The entire import is validated before changes become visible. Timed imports
without a zone use UTC. Use UTC or IANA time zones. The grain supports
recurring events, exception dates and detached occurrences. It preserves
alarms and attendees for clients, but does not deliver reminders or invites.

To sync with a CalDAV app, sign in to Darude over HTTPS.

1. From **My grains**, open the calendar's **…** menu and select **Device passwords**.
2. Name the device and choose **Create password**. Copy the full server URL,
   username and one-time display of the generated password.
3. Add a CalDAV account in your app using the full URL, including the path
   and final slash. Select the Calendar collection. Use a separate password
   for each device.
4. Choose **Revoke** in the same menu to stop future requests. Removing
   the share also cuts off the device. Clients may retain downloaded copies.

This is a single VEVENT collection. Clients need to accept an explicit server
URL and support collection discovery with PROPFIND. The server implements
calendar-query with time ranges, calendar-multiget, collection tags, ETags
and conditional PUT and DELETE. It doesn't implement domain discovery,
server-side scheduling, arbitrary property filters, sync tokens or tasks.

## Agents

Delegate [`calendar.v1`](calendar-v1.capnp) using ordinary Darude grants.
Give TARS only `busy` to look for free time. Use `view` for questions like
“Which days do we have soccer practice?” and `edit` to schedule events.

- `busy` and `events` take an inclusive start and exclusive end up to a year
  apart. Use dates or UTC timestamps. Advance `offset` by 100 while `more` is true.
- Use `event` for the full series and current version. Supply all fields to
  `save`. Use a fresh UUID and an empty version when creating. An existing
  event requires the current version for both `save` and `remove`.
- Use local wall times and an IANA zone for a timed series. For example,
  `2026-03-07T09:00` to `2026-03-07T10:00` in `America/New_York` with
  `FREQ=DAILY;COUNT=3` stays at 9 am through the daylight saving transition.

## Implementation and testing

The grain stores iCalendar resources by UID in an atomically replaced
snapshot. The limits are 10,000 resources, 256 KiB per resource and 32 MiB
in total. It uses no egress. Browser, CalDAV and agent writes share the same
store. The UI embeds FullCalendar, React, Lucide and Inter. Rebuild checked-in
assets and zone definitions with `npm ci && npm run build` under `ui/`.

Darude's opt-in `device_access: true` exposes only the grain host's
`/_darude/client/` subtree to HTTP Basic authentication with a device password.
The shell issues high-entropy random passwords and stores only their hashes.
The proxy checks the original grant, current rights and user on each request,
strips the credentials and forwards the normal grain identity headers.
Browser cookies cannot authenticate this route. Production servers need
HTTPS and must proxy DAV methods and headers to platformd.

From `platformd-rs`, run `cargo test --locked -p darude-calendar`. With
a debug platformd and packaged calendar, basic-chat and llm-fake, run
`python3 crates/apps/calendar/tests/packaged.py` with Playwright and Chromium.
Set `CALENDAR_CLIENT=1` with the Python `caldav` 3.7 package installed to run
client interoperability checks too.
