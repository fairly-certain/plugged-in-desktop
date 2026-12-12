# A repeatable input-to-display test

Part of [interactive streaming phase 1](interactive-streaming-plan.md). The [phone test](camera-latency.md) is available today. The Pico setup below is a proposed build. It still needs firmware, a runner and validation on the actual display.

**Decision.** Does a change make the correct remote response appear sooner on the Mac, including during the slowest presses? In [previous runs](linux-mac-cursor-check.md), decoding continued after the viewer became obscured. A decoded frame or a locally drawn pointer cannot tell us when the remote application visibly responded.

## Phase A. Check the shot before buying anything

Use the rear camera of either phone on a stand. Choose genuine sustained 240 fps if available, otherwise 120 fps. Film the Mac and a finger pressing Space together. Keep the two markers at similar heights in the picture. Use good lighting, fixed focus and exposure where available. Keep the original file and note the capture rate. Check for duplicated or missing frames before scoring.

Run the [offline target](../scripts/latency-target.html) locally first. Make 20 irregular presses at least a second apart. Repeat with the target on Linux and the Mac showing the remote session, with control enabled on a dedicated test desktop. Keep the screen position, brightness and refresh rate fixed. The previous view-only trials cannot be used for this.

**Pass** when the input motion, patch change and counter are readable frame by frame. Finger motion is an approximate start. Keep these trials separate from electronic triggers. The target measures a large change after a pause. Test continuous scrolling and dragging separately.

## Phase B. Build one USB tester

| Quantity | Part | Purpose |
| --- | --- | --- |
| 1 | [Raspberry Pi Pico H](https://www.raspberrypi.com/documentation/microcontrollers/pico-series.html), original RP2040 with headers | Acts as a USB keyboard, timestamps the trigger and reads the sensor. |
| 1 | USB data cable, Micro-B at the Pico and USB-C at the Mac, or a suitable adapter | Power, keyboard reports and serial results over one cable. |
| 1 each | 400-point solderless breadboard and normally open momentary pushbutton that fits it | Hold to arm a bounded run. Press again to abort. |
| 1 set | Male-to-male and male-to-female jumper leads, long enough to reach the patch | Connect the button, sensor cable and marker LED. |
| 1 | [DFRobot Gravity SEN0043](https://www.dfrobot.com/product-274.html) TEMT6000 analogue module with cable | Position a single assembled sensor board at the screen. No separate sensor load resistor needed. |
| 1 each | Ordinary 5 mm red LED and 330 Ω through-hole resistor | Place the trigger marker beside the patch at the same height in the camera frame while the Pico stays on the desk. |
| 1 | Short black paper tube and a freestanding holder | Shield the sensor from the room and the marker LED. Keep pressure and adhesives off the panel. |

Disconnect USB before wiring. See the [Pico pinout](https://pip-assets.raspberrypi.com/categories/610-raspberry-pi-pico/documents/RP-008309-DS-1-Pico-R3-A4-Pinout.pdf).

| Connection | Proposed Pico H pins |
| --- | --- |
| Button, opposite contacts | GP15 (20) and GND (18), internal pull-up enabled in firmware |
| SEN0043 supply (+) | 3V3(OUT) (36) |
| SEN0043 ground (−) | AGND (33) |
| SEN0043 analogue signal | GP26/ADC0 (31) |
| LED anode | GP14 (19) through 330 Ω |
| LED cathode | GND (23) |

Check the labels on the module before connecting the cable. DFRobot has changed pin order between revisions. Use 3.3 V throughout. Keep 5 V away from the ADC.

Choose a fixed refresh rate if supported and record the actual setting. Disable automatic brightness for the run. Aim at mid-height inside the changing rectangle, clear of the digits. Leave an adjacent patch visible to the phone at the same height as the LED.

With keyboard output disabled, sample black and white manually over many refreshes to check for backlight flicker. Pulse the LED with the target stationary to rule out stray light. Reject overlapping or clipped levels. Set the threshold halfway between the two stable levels and reset the target to 0000. The module specifications give no timing guarantee. Measure the assembled rig before claiming accuracy.

**Pass** when a local run of 20 electronic triggers gives 20 corresponding transitions and correct counter values on film. Check both lightening and darkening. Investigate disagreements larger than a camera frame, systematic offsets and false transitions before scaling up.

## Phase C. Run without continuous video

1. Boot disarmed. Use a dedicated test session. Require a physical arm action and a live runner checking viewer visibility, focus, control permission and target readiness before each trigger. Test abort, focus loss and disconnect before leaving a batch alone. Release any held key and disarm on failure or completion. Never auto-resume.
2. Flash the LED and timestamp the trigger immediately before queuing one USB Space press and release. Log USB press transfer completion separately so the primary result includes polling delay. On the same Pico clock, record the first crossing of the calibrated midpoint in the expected direction. Confirm it persists to reject noise. This measures a generated key event through to screen light. It excludes a real mouse switch, trackpad or touchscreen.
3. Keep one trial outstanding. Log trial number, direction, trigger and crossing times, sampling interval and outcome over USB serial. Stop and retain the evidence on the first timeout, extra transition, unexpected state or lost guard.
4. Check the final counter (0100 after 100 presses from 0000). A correct total can hide a missed press followed by a duplicate. Verify each displayed ID separately with the camera or a viewer-side check of the digits. Label unverified runs as brightness transitions only.
5. Alternate local, Plugged In and Somewhere runs. Add Moonlight with Sunshine where available. Use the same key, screen patch and conditions. After the pilot, repeat batches of at least 100 attempts per configuration at random intervals of 1.2 to 2.2 seconds. Report misses and wrong responses for every run. Only compare median, P95 and worst delay for complete runs, checking brightening and darkening separately. Keep camera records separate from sensor timing. Use the [camera scorer](../scripts/score_camera.py) only for actual camera frames.

## What's Next

Keep a short local phone recording first. Once the hardware is available, check the sensor with keyboard output disabled. Then implement and validate a single armed trigger before enabling batches.
