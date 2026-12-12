# A repeatable input-to-display test

Part of [interactive streaming phase 1](interactive-streaming-plan.md). The [phone test](camera-latency.md) is available today. The Pico setup below is a proposed build. It still needs firmware, a runner and validation on the actual display.

**Decision.** Does a change make the correct remote response appear sooner on the Mac, including during the slowest presses? In [previous runs](linux-mac-cursor-check.md), decoding continued after the viewer became obscured. A decoded frame or a locally drawn pointer cannot tell us when the remote application visibly responded.

## Phase A. Check the shot before buying anything

Use the rear camera of either phone on a stand. Choose genuine sustained 240 fps if available, otherwise 120 fps. Film the Mac and a finger pressing a wired mouse button together. Keep the two markers at similar heights in the picture. Use good lighting, fixed focus and exposure where available. Keep the original file and note the capture rate.

Run the [offline target](../scripts/latency-target.html) locally first. Make 20 irregular presses at least a second apart. Repeat with the target on Linux and the Mac showing the remote session, with control enabled on a dedicated test desktop. Keep the screen position, brightness and refresh rate fixed. The previous view-only trials cannot be used for this.

**Pass** when the input motion, patch change and counter are readable frame by frame. Finger motion is an approximate start. Keep these trials separate from electronic triggers.

## Phase B. Build one USB tester

| Quantity | Part | Purpose |
| --- | --- | --- |
| 1 | [Raspberry Pi Pico H](https://www.raspberrypi.com/documentation/microcontrollers/pico-series.html), original RP2040 with headers | Acts as a USB keyboard, timestamps the trigger and reads the sensor. Its onboard LED marks the trigger for the camera. |
| 1 | USB data cable, Micro-B at the Pico and USB-C at the Mac, or a suitable adapter | Power, keyboard reports and serial results over one cable. |
| 1 each | 400-point solderless breadboard and normally open momentary pushbutton that fits it | Hold to arm a bounded run. Press again to abort. |
| 1 set | Male-to-male and male-to-female jumper leads, long enough to reach the patch | Connect the button and position the sensor away from the board. |
| 1 | [Vishay BPW85C](https://www.vishay.com/docs/81531/bpw85a.pdf) two-lead phototransistor | Detect the display changing brightness. Buy a spare if convenient. |
| 1 each | 1 kΩ, 4.7 kΩ, 10 kΩ and 47 kΩ through-hole resistors | Try one at a time to get clear, unclipped light and dark readings. |
| 1 | Short black paper tube and a freestanding holder | Shield the sensor from the room and the marker LED. Keep pressure and adhesives off the panel. |

Disconnect USB before wiring. See the [Pico pinout](https://pip-assets.raspberrypi.com/categories/610-raspberry-pi-pico/documents/RP-008309-DS-1-Pico-R3-A4-Pinout.pdf).

| Connection | Proposed Pico H pins |
| --- | --- |
| Button, opposite contacts | GP15 (20) and GND (18), internal pull-up enabled in firmware |
| Sensor collector | 3V3(OUT) (36) |
| Sensor emitter | GP26/ADC0 (31) |
| Load resistor, start with 10 kΩ | GP26/ADC0 (31) to AGND (33) |

Check lead orientation against the sensor drawing. Keep 5 V away from the ADC.

Aim at a solid area inside the changing rectangle, clear of the digits. Leave an adjacent patch visible to the phone at the same height as the LED. Check both steady states over many refreshes, including backlight flicker. Pulse the LED with the target stationary to rule out stray light. Reject overlapping or clipped levels. The sensor's data sheet timing uses a different load and supply. Measure the assembled rig before claiming accuracy.

**Pass** when a local run of 20 electronic triggers gives 20 corresponding transitions and correct counter values on film. Check both lightening and darkening. Investigate disagreements larger than a camera frame, systematic offsets and false transitions before scaling up.

## Phase C. Run without continuous video

1. Boot disarmed. Use a dedicated test session. Require a physical arm action and a live runner checking viewer visibility, focus, control permission and target readiness before each trigger. Test abort, focus loss and disconnect before leaving a batch alone. Release any held key and disarm on failure or completion. Never auto-resume.
2. Flash the LED and timestamp the trigger immediately before queuing one USB Space press and release. On the same Pico clock, record the first crossing of the calibrated midpoint in the expected direction. Confirm it persists to reject noise. Include the USB polling wait. This measures a generated key event through to screen light. It excludes a real mouse switch, trackpad or touchscreen.
3. Keep one trial outstanding. Log trial number, direction, trigger and crossing times, sampling interval and outcome over USB serial. Stop and retain the evidence on a timeout, extra transition, unexpected state or lost guard. A single sensor cannot read the counter. Verify sequence separately with the camera or a viewer-side check of the displayed digits. Label unverified runs as brightness transitions only.
4. Alternate local, Plugged In and Somewhere runs. Add Moonlight with Sunshine where available. Use the same key, screen patch and conditions. After the pilot, repeat batches of at least 100 attempts per configuration at irregular intervals. Report median, P95, worst delay, misses and wrong responses. Keep failures and camera records separate from sensor timing. Use the [camera scorer](../scripts/score_camera.py) only for actual camera frames.

## What's Next

Keep a short local phone recording first. Once the hardware is available, check the sensor with keyboard output disabled. Then implement and validate a single armed trigger before enabling batches.
