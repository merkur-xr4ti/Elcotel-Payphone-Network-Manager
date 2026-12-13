# Payphone Network Manager

A desktop program for running a network of **Elcotel Series 5 payphones**: customers, contracts,
sites, phones, routes and technicians; service and alarm handling; work orders; cost accounting
and commissions; poll lists; and calling the payphones themselves to read their counters,
cashbox, alarms and call records and to send them rate files.

It is a modern rebuild of the Windows 3.x program *PNM Plus* (Payphone Network Management
System Plus), written in Rust with [egui](https://github.com/emilk/egui). It keeps the original's
classic grey layout and screen names.

![Navigation and the main menu](docs/screenshots/main.png)

## Disclaimer

This program was **created with AI**, using the **decompiled source code of the original
payphone management software (PNM Plus)** as its reference. Its communication with payphones was
**tested against an emulated Elcotel Series 5 payphone** running the phone's own firmware, and
reading a phone was also tried on one real Series 5 (program 05.09.00, see [Credits](#credits)). It was not tested
against every real phone or firmware version. Use it with care on phones in service.

It is not made, endorsed or supported by Elcotel or QuorTech Solutions. "Elcotel", "PNM Plus" and
"QuorTech" are names of their respective owners and are used here only to describe compatibility.

## Contents

- [Features](#features)
- [Screenshots](#screenshots)
- [Building](#building)
- [Connecting to payphones](#connecting-to-payphones)
- [The payphone communication protocol](#the-payphone-communication-protocol)
- [Command line](#command-line)
- [Project layout](#project-layout)
- [Tests](#tests)
- [Credits](#credits)

## Features

- **Payphone administration**: a Navigation screen that links customers, contracts, sites,
  phones, routes and technicians, with a detail screen for each. Phones keep their model, serial
  numbers, security values (Phone ID, PNM password, owner bypass), cashbox, keys, rate and tax
  templates, operational files and when each was last sent to the phone.
- **Calling payphones** (Dial Payphone): read software versions, status (cashbox, last
  collection, totalizer, alarms, the phone's clock), call counters, call records (SMDR) and the
  phone's data block; set the phone's clock and totalizer; clear its alarms; send a `.R94` rate file or a speed dial list
  (codes \*20-\*69) and have the phone store it; send a program (firmware update) file; send a single raw
  command byte to try things out. Every byte sent and received is shown in the results log.
- **Not working yet**: ~~Download Priority Parsing~~, ~~Download Registers & Options~~,
  ~~Download Messages~~ and ~~Download Rep/Cards~~. The phone's format for these files isn't
  known, so nothing is sent; the program shows them crossed out wherever commands are picked.
- **Voice branding**: make the owner's spoken message from a recording and send it; the phone
  plays it before the 0+ calls its options choose (see "Voice branding"). Turn it
  on or off, hear the setting, play or erase the message by remote voice telemetry: a voice call
  where the app keys the registers and records what the phone says (see "Remote voice
  telemetry").
- **Calls home**: the modem can wait for phones that call in on an alarm, answer them, find the
  phone by its station id and save its alarms, cashbox and call counts. The built-in SIP modem
  waits too, registered with the SIP provider. Set Call Home tells a phone the number to call and
  which alarms make it call.
- **Three ways to reach a phone**: a Hayes modem on a serial port, a modem reached over TCP, or the
  **built-in SIP modem**, which places (and takes) calls over SIP and plays real modem tones itself
  (Bell 212A at 1200 bit/s or Bell 103 at 300 bit/s).
- **Bad lines**: a reply that arrives damaged is asked for again, and a call that fails on the
  line, or a download that reaches the phone damaged, is dialed again after a random wait (6 to
  16 seconds at first). Every call's log is kept in
  a file, and says in plain words why a call failed.
- **Poll lists**: lists of phones and commands run on a half-hourly schedule or on demand; calls
  are queued and made one at a time.
- **Service management**: phone status and alarm handling (with the site contact and the
  route's technician), work orders, customer service records with a refund letter, diagnostics
  (call records and call counts), contact history and a RAM image / security view.
- **Business administration**: cost accounting journal with totals and a summary by account
  code, commission calculation per contract, charged-rate and tax-rate templates, account codes,
  journal purge.
- **Configuration**: rate files, speed dial, priority parsing, scrolling messages, rep/cards,
  registers & options and voice files (priority parsing, messages, rep/cards and registers &
  options can be edited but not sent yet); phone macros; global changes to groups of phones; system
  and modem settings with editable PNM command codes.
- Statistics, information messages, database backup.

Everything is kept in one JSON file, `%APPDATA%\PayphoneManager\database.json` (on other systems
`~/PayphoneManager/database.json`). A first start creates a small sample network to explore. The
logs of the last 200 calls are in the folder `call-logs` beside it (the **Open Call Logs** button in
Dial Payphone opens it). They never hold a password, but they do hold phone numbers and phone IDs.

## Screenshots

| | |
|---|---|
| ![Phone detail](docs/screenshots/phone-detail.png) **Phone Detail** | ![Dial payphone](docs/screenshots/dial-payphone.png) **Dial Payphone** |
| ![Modem settings](docs/screenshots/modem-settings.png) **Modem Settings** (built-in SIP modem) | ![Phone status and alarm](docs/screenshots/phone-status-alarm.png) **Phone Status / Handle Alarm** |
| ![Site detail](docs/screenshots/site-detail.png) **Site Detail** | ![Poll lists](docs/screenshots/poll-lists.png) **Poll List Maintenance** |
| ![Work orders](docs/screenshots/work-orders.png) **Work Order Management** | ![Cost journal](docs/screenshots/cost-journal.png) **Cost Accounting Journal** |
| ![Configuration files](docs/screenshots/configuration-files.png) **Configuration Files** | ![Diagnostics](docs/screenshots/diagnostics.png) **Phone Diagnostics** |
| ![Global changes](docs/screenshots/global-changes.png) **Global Phone Changes** | ![Statistics](docs/screenshots/statistics.png) **Statistics** |
| ![Speed dial](docs/screenshots/speed-dial.png) **Speed Dial File Editor** | ![Program file](docs/screenshots/program-file.png) **Program File Editor** |
| ![About](docs/screenshots/about.png) **About** | |

The pictures show the built-in sample data. They are made by the program itself:
`payphone-manager --screenshot <file.png>` draws the window and saves it, and the environment
variable `PAYPHONE_SCENE` opens extra windows first, for example
`PAYPHONE_SCENE=phone` or `PAYPHONE_SCENE=status,handle`. The scene names are in `src/app.rs`.

## Building

You need a stable Rust toolchain ([rustup.rs](https://rustup.rs)).

```sh
cargo build --release
cargo run --release
```

Notes for Windows with the **GNU** toolchain (`x86_64-pc-windows-gnu`):

- `Cargo.lock` pins a few Windows binding crates (`arboard`, `chrono`, `libloading`,
  `parking_lot`, `webbrowser`) to versions that link through import libraries. Newer versions use
  `raw-dylib`, which needs an assembler the toolchain doesn't ship. Avoid a blanket
  `cargo update`.
- `build.rs` lets the linker use Windows' own `shlwapi.dll`, which the bundled MinGW libraries
  lack. Nothing changes on other targets.

The MSVC toolchain, Linux and macOS need neither workaround.

## Connecting to payphones

Open **Configuration > Modem/Communications Settings** and choose a connection:

| Connection | What it is | Settings used |
|---|---|---|
| Modem on a serial port | A Hayes-compatible modem on a COM port (a real modem, or a virtual one through a COM-port pair) | Comm port, speed, init strings, dial prefix |
| Modem on a network port (TCP) | A Hayes-compatible modem that accepts AT commands over TCP | Network address (`host:port`), init strings, dial prefix |
| Built-in SIP modem | A modem inside the program: it places the call over SIP and makes the modem tones itself | SIP server, port, user name, password |

For each phone, **Phone Detail** holds what the phone checks at logon:

- **Phone ID**: the phone's station ID, register 402.
- **Password**: its PNM password, register 403.
- **Dial String**: what to dial, as a number or a `sip:` address. When it's blank, the program
  dials the site's dial prefix followed by the ANI.

The character format must be **8N1**. The phone ignores a logon sent as 7E1, because the top bit of
every byte is turned into parity. The built-in SIP modem always uses 8N1; set an external modem the
same way.

**Test Modem** asks a serial or network modem who it is. For the built-in SIP modem it logs in to
the SIP server and says whether the server took the user name and password. It doesn't place a
call, and the modem never registers: it only calls out, and the server asks for the login at
each call.

### When a call fails

| The log says | Meaning | Dialed again |
|---|---|---|
| the SIP provider got no reply from the phone's line (503 ... after 32 s) | your account and the number are fine, but the provider heard nothing from the phone's end: its line or telephone adapter is offline, or just out of reach | yes |
| the SIP provider refused the account or the call (401, 403) | wrong SIP user name or password, or no credit | no |
| the number isn't in service or is mistyped (404, 484) | check the phone's Dial String | no |
| something answered, but not the phone's modem | a person, voice mail, or the wrong number | yes |
| No response to ..., kept arriving damaged | a noisy line, or an adapter that compresses sound: it should use G.711 (PCMU), with echo cancelling and fax detection off | yes |
| ... reached the phone damaged (a bad line) | the phone says nothing more after a damaged frame (the file header, or a block of a rate or speed dial file), so the call is dialed again, at least 35 s later: the phone keeps the line for about 30 s first. A program sent in pieces carries on where it stopped | yes |
| BUSY, the line is busy (486) | the phone is still on an earlier call or still hanging up | yes, at least 30 s later, without using up a redial |
| Phone did not accept password, Station ID not accepted | check the Phone ID and Password in Phone Detail | no |

Modem Settings sets how many times to redial and the shortest and longest wait between calls.
A busy line doesn't count as a redial: up to 10 busy lines are dialed again on top. Cancel Call
also stops the redialing. A program (firmware) download is never started over by itself when the
phone refused it.

## The payphone communication protocol

This is the protocol PNM Plus uses to manage Elcotel Series 5 payphones. It is reconstructed from
three sources, which agree:

- the decompiled PNM Plus communications module (`CommCtl...` routines);
- the phone firmware's own command handling, run in an emulator;
- a probe of every command byte against the stock firmware (PCM 05.04.04).

### Line and modem

| | |
|---|---|
| Modulation | Bell 212A (1200 bit/s DPSK) or Bell 103 (300 bit/s FSK); the phone's modem answers |
| Characters | 8 data bits, no parity, 1 stop bit (8N1) |
| Modem control | Hayes AT commands: `ATDT<number>` to dial, wait for `CONNECT`; `+++` (with a guard time before and after) then `ATH` to hang up |
| Settle time | After `CONNECT`, wait **3.5 seconds** (PNM: 0.5 s + 3 s) before the logon. A logon sent sooner is ignored, and later tries in the same call are ignored too |

### Framing

All multi-byte numbers are little-endian. Three kinds of message travel on the line:

- **Command** (PC to phone): `02 <cmd> 03`
- **Data frame** (either way): `<len lo> <len hi> <data...> <sum>`, where `sum` is the low byte of the
  sum of the data bytes.
- **Reply to a query** (phone to PC): `06` followed by a data frame, that is
  `06 <len lo> <len hi> <data...> <sum>`.

Single-byte answers:

| Byte | Meaning |
|---|---|
| `06` ACK | accepted / go ahead |
| `07` | station ID accepted (logon) |
| `0B` | settings stored in EEPROM |
| `0C` | refused to store (settings stay in battery RAM) |
| `0F` | nothing to send (for example no call records) |
| `15` NAK | rejected (wrong password, bad block: send again) |
| `18` | unknown command |
| `19` | could not reload; after a file block: the data ran past the end of the file |
| `1B` | download header refused (not a kind of file the phone takes, or the wrong major version) |

### Session

1. **Logon**: `02 <station ID digits> 03`. Each digit is sent as its value (0-9), not as ASCII,
   and the ID is left-padded with zeros to at least 4 digits. A 10-digit ID is packed two digits
   per byte, with the first byte as `(d1 - 2) * 16 + 128 + d2`. The phone answers `07`. PNM tries
   three times.
2. **Password**: `02 90 03` (the phone answers `06`), then a 24-byte data frame:

   | Bytes | Content |
   |---|---|
   | 0-6 | the last 7 digits of the phone's ANI, as values 0-9 |
   | 7 | flags: bit 0 = set the phone's clock from bytes 8-13 (PNM always sends `01`); bit 1 is kept by the firmware (F0A0), use unknown |
   | 8-13 | the PC's clock: minute, hour, weekday (Sunday = 1), day, month, year (two digits). Minute, hour, day, month and year are BCD |
   | 14 | `enc(password length)` |
   | 15-22 | `enc()` of each of the 8 password characters, padded with `00` |
   | 23 | `enc((length + sum of the characters) mod 256)` |

   `enc(x)` inverts the byte and rotates it right by one bit: `v = 255 - x; enc = (v >> 1) | ((v & 1) << 7)`.
   The phone answers `06`, or `15` for a wrong password. With flags bit 0 set, the firmware
   writes that time into its clock chip (routine A12F, then D2C3), with the seconds at 00.
   **This is how PNM sets a phone's clock**; the firmware also has a command for it (`89`). "Set
   Date/Time" logs on with the flag set and then reads the clock back with `09` to check it.
   Modem Settings can turn off setting the clock at every other logon.
3. **Queries and actions**: see the command table below.
4. **Hang up**: `02 01 03`, then the modem escape and `ATH`.

### Commands (stock Series 5 firmware)

The table is the same in PCM 05.04.04 and 05.09.00 (C3C9 in the ROM).

| Cmd | What it does | Reply |
|---|---|---|
| `01` | end the session | `06` |
| `08` | reload rates and options from EEPROM into RAM | `06` (`19` when there is nothing to reload) |
| `09` | read the phone's clock | 6 bytes: minute, hour, weekday, day, month, year (BCD) |
| `0D` | start of the call records (SMDR) | header, or `0F` when there are no records |
| `0E` | next call-record block | up to 8 records of 64 bytes, or `0F` at the end; only then does the phone erase them |
| `13` | software versions | 15-16 bytes, see below |
| `20` | status; the phone then marks its alarms as reported and forgets the last collection | 48 bytes, see below |
| `21` | call counters | 304 bytes: 150 16-bit counters by call type, then the totalizer. PNM uses the first 101 |
| `22` / `A2` | read / write the options (512 bytes from C040; they include the password) | data frame / `06`, then a data frame |
| `24`, `25` | event log: next block / first block (PNM's RAM image) | 507 bytes, starts with the model and version text (for example `LP050404`); `0F` at the end |
| `27` | **zero** the cashbox, last collection and all call counters | `06` |
| `28` | clear the alarms | a status reply |
| `29` | store RAM settings in EEPROM | `06`, then `0B` (stored) or `0C` (refused) |
| `2B` | set the cashbox | `06`, then a data frame: 2 bytes, units of 5 cents |
| `89` | set the clock | `06`, then a data frame: the 6 bytes `09` gives |
| `90` | password follows | `06`, then the password frame |
| `91` | set the totalizer | `06`, then a data frame: 4 bytes, units of 5 cents |
| `A0` | status, without changing anything in the phone | 48 bytes, the same as `20` |
| `A3` | file header or block follows (file download) | `06`, then a data frame |

`23`, `26`, `2A` and `AA` belong to file uploads and other data this program doesn't use. Every
other byte answers `18`. Modem Settings lets you change most command codes. The Send box in
Dial Payphone sends any of them as it is: **`27` erases the phone's counts at once.**

**Status.** Because `20` has the phone forget its alarms, a reply damaged on the way would lose
them. This program reads the status with `A0` first, as often as it needs to, and sends `20`
only once the alarms are safely here.

**Damaged replies.** When the sum is wrong, the reply stops partway or nothing comes, the program
waits for the line to go quiet and asks again, three times in all. A damaged block of call
records can't be asked for by itself, so the records are read again from the header.

**Downloads that arrive damaged.** The firmware's frame receiver (05.09.00, AB78-ABE5) has no
"send it again". When a header or a block arrives with a wrong sum, or a byte short or long, the
phone says nothing, takes nothing more and hangs up after 30 seconds. So when no answer comes
(3 seconds for a header, 12 for a block), the program hangs up, dials again and starts the file
over. A `15` is still honoured by sending the frame again, as PNM does.

**How loud to talk.** On the real phone, the built-in modem's loudness decided everything. At an
amplitude of 600 (of 32767) every long frame arrived damaged, and at 12000 too; from 1200 to 6000
the line carried 20 to 40 seconds of data between faults. The modem sends at 2400. After each SIP
call the log also says how many of our audio packets the SIP server missed ("audio to the phone:
... 0 lost, jitter 2 ms"), from its RTCP reports. If that reads 0 lost and downloads still arrive
damaged, the trouble is past the server, between it and the phone.
**Left-out stop bits.** Modem chips leave out a stop bit now and then (V.14 allows one in eight
characters) when characters come faster than the line takes them. The built-in modem takes the
next start bit in its place, so nothing is lost.

**Line test.** The word `linetest` (see Command line) sends up to ten 600-byte frames the phone
checks and then refuses: each is a download header with byte 2 = `01`, answered `1B` when it
arrived whole and by silence when it didn't. It shows how long the line carries data without a
fault, and changes nothing in the phone.
**Set Totalizer** writes the amount typed in Dial Payphone and reads it back. A phone whose
totalizer was never set answers with whatever its memory started with: the real phone read
$167,033,765.65. Amounts over $1,000,000 are shown as "never set" and aren't saved.

### Reply layouts

Offsets are into the data of the reply.

**Versions (`13`)**

| Bytes | Content |
|---|---|
| 0-2 | program version, one number per byte (`05 04 04` = 05.04.04) |
| 3-7 | serial number, 10 BCD digits |
| 8 | program version letter (space when none) |
| 9-11 | ROM chip version |
| 12 | chip version letter |
| 13-14 | model code |

**Status (`20`)**

| Bytes | Content |
|---|---|
| 0-1 | cashbox, in units of 5 cents |
| 2-3 | last collection, in units of 5 cents |
| 4-35 | 32 alarm bytes: byte *n* (counting from 0) is alarm *n*; non-zero means raised (see [Alarms](#alarms)) |
| 36-41 | the phone's clock: minute, hour, weekday, day, month, year (BCD) |
| 42-43 | an amount in units of 5 cents (purpose unknown) |
| 44-47 | totalizer, 32 bits, in units of 5 cents |

**Call counters (`21`)**: 16-bit counters indexed by call type (1-based). PNM sums them into its
categories:

| Category | Counters |
|---|---|
| Local coin | 5, 20 |
| Other coin | 6-9 |
| Zero plus | 41-56, 72-75 |
| Zero minus | 34, 37, 38 |
| Dial around | 10, 11, 14 |
| Debit card | 100 |
| Dataport | 99 |
| Other | everything else |

**Call record (SMDR), 64 bytes each**

| Bytes | Content |
|---|---|
| 12-19 | number dialled, two BCD digits per byte (`B` = `*`, `C` = `#`, `F` = unused) |
| 20, 21, 22, 23 | month, day, hour, minute (BCD) |
| 25-26 | duration in seconds |
| 27-28 | price |
| 29 | call type (named with the same groups as the call counters; type 21 is "Call Home") |
| 30 | macro number |
| 46 | year (BCD, two digits) |
| 47-56 | dial-around number (BCD digits) |

Call records only build up on a phone whose recording is turned on. In the emulator, a stock
board with factory options never built any up over many calls, so an empty answer (`0F`) is
normal for such a phone. Billing records (alarm 20) are kept only with option C247 bit 6 (or
flag F11C bit 4).

The program names a record's call type with the same groups PNM uses for the call counters; see
the table above, plus type 21 for "Call Home". This is inferred, because the counters are kept
per call type. A record of another type whose number is one of the firmware's **carrier access
numbers** (1-800-877-8000, 1-800-888-8000 and 950-1002, tables at 434E-436E) is filed as Dial
Around.

### Alarms

The firmware keeps one byte per alarm at address F356 + *n* (bit 0 raised, bit 1 already
reported to PNM), and the status reply carries the same bytes. The names come from Elcotel's
LP firmware manual:

| Alarm | Meaning | Alarm | Meaning |
|---|---|---|---|
| 1 | SMDR buffer damaged | 12 | Change in master block |
| 2 | Handset | 13 | Entry into telemetry mode |
| 3 | Cash vault / bypass code | 14 | Bad downloaded program |
| 4 | Program running from ROM (raised at every start-up) | 15 | SMDR buffer 80% full |
| 5 | Rate RAM reload (rates and options reloaded from EEPROM) | 16 | SMDR buffer 100% full |
| 6 | Cash box trigger (over the options' limit) | 17 | Bad registers and options |
| 7 | Cash box full | 18 | Force call home |
| 8 | Inactivity (no completed call for the set hours) | 19 | Validation system |
| 9 | Coin jam / walk away | 20 | Billing records buffer 100% full |
| 10 | Bad rates (factory options restored) | 21 | Clock |
| 11 | Call counts cleared | 28 | Low battery |

PNM Plus leaves alarm 4 out of the list it shows, because it is raised at every start-up, and so
does this program. A factory-fresh stock 5.4.4 board reports alarms 4 and 10.

What raises each alarm, traced in the stock firmware. Every alarm is raised by one routine (3656)
with the alarm number in register A. The Handle Reported Alarm window shows these explanations.

| Alarm | Raised at | Trigger |
|---|---|---|
| 1 | 270A, 276F | SMDR buffer check (not traced further) |
| 2 | 3693 | sound on the line-energy detector at two hang-ups in a row |
| 3 | 567D | `#` and the 3-digit cash vault code (option CA0A) keyed on the phone |
| 4 | 3205, 331B | every start-up |
| 5 | 24F9 | rates and options reloaded from EEPROM |
| 6 | 2E9E | cash box over the limit in the options (CACA) |
| 8 | B9F2 | inactivity countdown from option CACC ran out |
| 9 | 6AAD | coin jam / walk-away countdown from option CACD ran out |
| 11 | 26A9, 5CD3 | call counts cleared |
| 12 | 60EA | options C040-C23F no longer match their checksum (F03B) |
| 13 | 60D1 | telemetry flag set (how it is reached isn't known) |
| 14 | 3105 | downloaded program check (not traced further) |
| 15, 16 | BC14, BC28 | SMDR record count at or over the 80% / 100% limits |
| 17 | 2948 | registers and options check at start-up |
| 18 | 5CC9 | force call home (also sets option CAC7 bit 1) |
| 20 | 8E54, 8E84 | 100 or more billing records |
| 21 | 7342 | clock check failed |
| 28 | via F214 | battery check found the battery low |

The firmware also raises alarms 23, 27 and 30, which aren't in Elcotel's table; this program lists
them as "Raised by the firmware, not in Elcotel's alarm table".

### Calling home

A Series 5 phone can call its host by itself when an alarm is raised. Options CAC5-CAC9 hold one
bit per alarm; on a new board, alarm 5 is set to call home. The phone:

1. waits a set time (address F353 counts it down);
2. takes the line with the handset on hook and dials the host number stored at C984 (a second
   number at C994, tried in turn);
3. connects as the calling modem (PNM Plus logs this as call type 21, "Call Home (Alr/SMDR)").

Once the modems connect, the host logs on differently from a call it places (routine 9F28,
checked against the emulated 05.04.04 firmware):

| Step | Host -> phone | Phone -> host |
|---|---|---|
| 1 | `02 03` (who is calling?) | `06 02 <station id> 03`: one digit a byte, or a 10-digit id packed as in the logon |
| 2 | the same `06 02 <station id> 03` back | `07` (accepted) |
| 3 | the password command and message, as on any call | `06` |

Then the usual commands work, and `02 01 03` ends the call. The phone can miss a question that
comes right after the carrier, so the host asks every 6 seconds. A station id with the digit 3
has the end mark's byte in it, so the answer is read to its last `03` once the phone stops
sending. Three wrong answers in step 2 end the call.

**Wait for Calls Home** in Dial Payphone keeps the modem waiting: when the line rings the program
answers (`ATA`; `ATS0=0` stops the modem answering by itself), asks who is calling, finds the
saved phone whose Phone ID is that station id, logs on with its password, and reads its alarms,
cashbox and call counts (call records are left for a poll that asks: the phone erases them once
they're read). Reading the alarms tells the phone they were reported, which clears the ones that
called. What it reads is saved as a contact under that phone, its log in `call-logs`. Calls you
place still go out: waiting stops for them and starts again after.

**Through the built-in SIP modem**, waiting registers the SIP account with the SIP server (signing
in with its password, and registering the address the server sees when the computer is behind a
router), renews the registration before it runs out and sends a small packet every 20 seconds
so the router keeps the way open. A call to the account's number then rings: the modem says
`RING` every 6 seconds, `ATA` answers it with 200 OK and the computer's audio address, and the
software modem answers in the high band (Bell 103 at 300 bit/s, or 212A at 1200) until it says
`CONNECT`. A call that stops ringing before it's answered (CANCEL) is let go; a second call while
one is up is turned away as busy. When waiting stops, the registration is taken back, so calls
to the number go back to wherever the SIP provider sends them otherwise. The number the phones
call must be the SIP account's number (a DID routed to that account at the provider).

**Set Call Home** (a command in Dial Payphone, and `callhome:NUMBER[:ALARMS]` on the command line)
tells a phone where and when to call: it writes the host number (option C984: a length byte, then
one digit a byte) and the call-home alarm bits (CAC5-CAC9) into the phone's battery RAM with two
small download files, then asks the phone to store its settings. The number and alarms come from
Modem Settings, "Phones call home to" and "Alarms that call home" (blank: 3 4 5 6 7 9 14 16 18 20
28). The phone recomputes its options checksums after each download (routine 28FA), so the
options stay valid. Alarm 4 is raised at every start-up, so with it set a phone calls home each
time it's switched on; keying `#` and the vault code raises alarm 3.

| Option | Battery RAM (bank 3) | Firmware address | Holds |
|---|---|---|---|
| host number | 31984 | C984 | length, then up to 15 digits |
| second host number | 31994 | C994 | the same (not set by this program) |
| call-home alarms | 31AC5 | CAC5-CAC9 | alarm n is bit (n-1)%8 of byte (n-1)/8 |

### Downloading a rate file (`.R94`)

1. Send `02 A3 03`; the phone answers `06`. Send a data frame of the file's first 52 bytes (the
   header); `06`.
2. The packed body starts at byte 268 of the file. It goes in blocks of at most 1024 bytes, and a
   block never ends on the first byte of a `00 nn` pair. Add `00 00` to the end of the last block.
   For each block, send `02 A3 03` (`06`), then the block as a data frame (`06`, or
   nothing at all if it arrived damaged).
3. Send `02 29 03` to store it in EEPROM. Wait for `0B`, which can take several seconds; `0C`
   means the phone refused. The firmware stores only when two things hold:
   - its options carry the signature an options-file (`.C94`) download writes, the text
     "RATES FOR PCM 5 (C) COPYRIGHT ...";
   - its rate and option checksums match.

   A phone in service normally passes both, but a factory-fresh phone answers `0C`. Its new rates
   still work from battery RAM; they just aren't saved in EEPROM.
4. Send `02 08 03` to have the phone reload its rates and options from EEPROM; `06`.

### Which file a download is

The firmware (routine A6AF) reads the header frame that follows the first `A3` and picks where
the file goes:

| Header | File | Goes to (battery RAM) |
|---|---|---|
| byte 0 = `06` | rates (`.R94`, 52-byte header frame), length in bytes 1-2 | 2000 |
| byte 2 = 0, byte 1 >= 80h | a file with a 168-byte header, length - 168 in bytes 4-5 | 6048 |
| byte 2 = 2, byte 1 < 80h, byte 5 = 80h | program (see below) | 38000, then low RAM 20100 |
| byte 2 = 3, byte 1 = 20h | registers and options | 1000 |
| byte 2 = 3, byte 1 = 30h | priority parsing (dialing patterns) | 0400 |
| byte 2 = 3, byte 1 = 35h | speed dial (`.S94`, 109-byte header frame), length in bytes 4-5 | 0A0E |
| byte 2 = 3, any other byte 1 | a file that names its own place: bytes 0-1 the address, bytes 4-5 the length | bytes 0-1 |

Any other header is answered `1B`. 05.04.04 and 05.09.00 have the same parser.

### Downloading voice files

A Series 5 phone speaks its standard prompts from its voice EPROM: a 27C010 chip (128 KB) of
one-bit CVSD prompts in two pages, read through port A3. No download changes those; new
standard prompts mean a new chip (ELCOMPILER's Voice ROM tab builds one from recordings). What a
download can change is **voice branding**: the owner's own short message, kept in the battery
RAM (see "Voice branding" below). That is what PNM's voice files are for.

PNM sends a voice file exactly like a speed dial file (fn1F5C and fn1DBC with the voice type):
`A3`, the first 109 bytes of its 168-byte header with byte 16 zeroed, then the packed body from
byte 168 in blocks, with no store afterwards. The phone takes it as one of the two header forms
that carry their own place: byte 2 = 3 (bytes 0-1 the address) or byte 2 = 0 with byte 1 >= 80h
(battery RAM 6048, the branding table). The phone's own upload of its event log (command `25`)
comes back in the first form: `00 D0 03`, length `00 10`.

"Download Voice" sends the file attached to the phone's voice file (Configuration > Voice Files)
this way, after the same checks the phone makes. It isn't sent when:

- it is a sound recording (WAV) or a chip image (64 or 128 KB). A recording can be made into a
  branding file first (the Voice Files window has a button for it);
- it is a rate, speed dial, priority parsing, options or program file, or a header the phone
  refuses;
- its unpacked body is longer or shorter than its header says (the phone would refuse the end,
  or wait for the rest);
- it would reach 3E000-3FFFF, the memory the phone works in while it takes the file.

The Voice Files window also says what the file would overwrite (speed dials, options, rates, the
event log...). In the emulator, a 4 KB file with the header `00 D0 03 00 00 10` went in as four
blocks, and the phone's next event log upload carried its bytes.

### Voice branding

Voice branding is the payphone owner's short spoken message, such as their company name. The
phone plays it before the calls the owner chooses, 0+ (operator-assisted) calls, by distance. It
was worked out from the firmware and tested in the emulator. It works the same in 05.04.04 and
05.09.00.

**Where it lives.** The firmware's prompt routine (6390-6449) plays prompts below 78h from the
voice chip. Prompts 78h and up come from the battery RAM:

- **Prompt table:** each prompt has a 4-byte entry (start, length, little-endian) in a table at
  36048. The table starts with prompt 78h, and 7Ah's entry is skipped.
- **Sound:** the routine reads the sound by DMA from 30000 + start.
- **Prompt 7Ah:** a fixed 4 KB clip at 38D00, outside the table.
- **Prompt 78h:** the branding message.
- **Prompt 79h:** the phone keeps it and checksums it, but nothing in either firmware plays it.

**How it gets there.** A PNM voice file is written exactly to 36048: header byte 2 = 0, byte 1 =
80h (bytes 0-1 are 8000h, the place in PNM's own numbering), and bytes 4-5 give the length with
the header. When the file is in, the phone does two things (AAEA):

- **It moves the two start addresses from PNM's numbering to its own.** Each byte changes on its
  own, with no carry between them:
  - prompt 78h: low byte + 48h, high byte − 20h;
  - prompt 79h: low byte − 38h, high byte − 20h.

  For example, 60C8 in the file became 4010 on the phone.
- **It keeps a checksum of each prompt's sound** at B0C4 and B0C6.

The body starts with the 80h-byte table, whose last four bytes (360C4-360C7) are where those
checksums go. After it, the sound runs up to the event log at 3D000, about 11.8 s at most.
Beyond 38000 a program download overwrites the end, because that's where the loader works.

**When it plays.** Only before 0+ calls; coin calls (local and 1+) never play it. The phone looks
up the call's class (EDF8) and the class's bit in option byte C248. The class is the rate
category of the number's price band in the phone's rate file (routine 85BB compares the band with
limits at F39C, made from the rate file's band counts per category), so it follows how far the
call goes:

| Bit | Option switch | Class | 0+ calls to |
|---|---|---|---|
| 4 | 168 | 1 | local numbers (category 1) |
| 5 | 169 | 2 | IntraLATA, local toll (category 2) |
| 6 | 170 | 3 | InterLATA, in-state long distance (category 3) |
| 7 | 171 | 5, 6, 7 | interstate (5), Canada, the Caribbean and 800 (6), category 5 (7) |

Checked on the emulated 05.09.00 board with a real rate file, a branding file made by this app and
one switch on at a time: with only 168 on, a 0+ call to a band 1 (local) exchange played it and
0+ calls to band 2 and band 3 exchanges didn't; with only 169 on, only the band 2 call did. 1+
calls to the same numbers were classes 1 and 2 but played nothing. Other area codes in the same
state were class 3, Canada and 1-800 class 6. Without a rate file every rated call is class 5.

If the bit is on, the phone plays prompt 78h, but only while its sound still matches the
checksum (5663). Otherwise it is skipped quietly. These bits also change other handling of those
calls (they are read in several places), and the low half of C248 has other per-class duties. So
the app never writes C248 itself: it flips switch 170 the way a person would, over remote voice
telemetry (see "Remote voice telemetry" below), which changes that one bit only.

Two telemetry registers act on the message:

- **Register 968** plays it again and again for a test (5D1E).
- **Register 971** erases the table: entries 78h and 79h become FFFF.

**Tried in the emulator** (05.09.00):

- A branding file made by this app went in. The phone's table then held prompt 78h at 360C8,
  3,113 bytes, exactly as intended.
- A 0+ call with switch 170 on played prompt 78h for 1.3 s, read from battery RAM 36124-36CDC.
- With the switch off, the same call asked for coins instead.
- A local coin call never played it.
- Over remote voice telemetry, register 968 played it to the caller.

**Making one.** In Configuration > Voice Files, attach a recording (a `.wav` file) and click
**Make a branding file from this recording**. `--make-branding RECORDING.wav` does the same from
the command line. The app:

- mixes the recording to one channel, trims its quiet ends and makes it as loud as it can
  without clipping;
- resamples it to 19,200 a second and codes it as the phone's CVSD codec plays it;
- writes `<name> branding.V94` beside the recording, with the start addresses already adjusted
  for the phone's change, and attaches it;
- also writes `<name> branding preview.wav`, which is how the phone will sound.

Send it with **Download Voice**. The window and the call log say how long the message is, and
warn when it points outside the file or runs past 38000. Then turn it on with **Turn Branding
On** (below), and check it with **Play Branding Message**.

### Remote voice telemetry

When a call to the payphone gets no modem answer, the phone's modem gives up after about 30 s
and the phone waits for keys (routine 9D40, option 104, on in the factory settings). The app
sends its keys as tone events (RFC 4733) when the SIP provider takes them, else as tones in the
audio. A person
keys `#` and the owner bypass code (register 400), then a register number. The phone reads the
register's number back and says its value. Right after an on/off register, `**` (or `*`, any
digit and `*`) **flips** it: on the emulated board `*1*` twice left switch 170 off again, and
`*0*` turned it off.

The app makes such calls with the built-in SIP modem: **Voice:** in Dial Payphone, pick an
action and click **Call**. It dials, waits for the phone's modem tones to stop, keys the tones
itself (in the audio, 120 ms each), listens, and saves everything the phone said as a WAV file
with the call logs.

| Action | Keys | What it does |
|---|---|---|
| Hear Branding Setting | 104, 170 | Tells whether switch 170 is on. Changes nothing. |
| Turn Branding On / Off | 104, 170, `**`, 170 (and `**`, 170 again if needed) | Sets switch 170 and checks it. |
| Play Branding Message | 968 | The phone plays the branding message; the recording keeps it. |
| Erase Branding Message | 971 | The phone forgets the message. |

The phone only says its values, so the app tells on from off by ear. The phone ends an answer
with the value word (prompt 2Fh for on and 30h for off on the emulated board). Option 104 must
be on for the call to work at all, so its answer gives the sound of "on". The app compares
loudness and zero-crossings, 20 ms at a time, allowing a shift of up to 0.2 s.

To set the switch, the app flips it once and compares the word before and after with "on".
Whichever is closer is on. If that's not the state wanted, it flips it back. If the two can't be
told apart, it flips it back and says so. Hear Branding Setting has only the one comparison, so
it says "probably".

**Tried in the emulator** (05.09.00, five calls in a row through SIP, `--telemetry`):

- Off → Turn Branding On → C248 40.
- Turn Branding On again → left on (flipped and flipped back).
- Hear → on.
- Turn Branding Off → 00.
- Hear → off.

The same word matched at 0.97-0.99; "on" against "off" at 0.84-0.85. On a real line the numbers
will differ, which is why setting it doesn't rely on a fixed threshold.

Not tried on a real phone yet. The phone may take a few rings to answer (register 408), so the
call waits up to 90 s. On the emulated board, a call placed a few seconds after the last one
went unanswered; half a minute later was fine.

### Voice chip images

What the phone says is on the chip, so the app reads chip images too. Attach one (a `.BIN`
dump of the 27C010, 128 KB, or 64 KB from a smaller chip) to a voice file in Configuration >
Voice Files, and the window lists its prompts and can save each one as a WAV file to listen to,
in a folder beside the image (`page1-031.wav` and so on). `--voice-rom FILE.BIN [save]` does the
same from the command line.

The layout is the one the firmware's prompt routine reads (as the Elcotel emulator and
ELCOMPILER read it): two 64 KB pages picked through port A3 bit 0; each starts with an index of
4-byte entries (start in the page, length, little-endian), `first start / 4` of them, ended by
an entry (0, 0); the sound is one-bit CVSD, least significant bit first, at 19,200 bits a
second. Page 1 is what the phone says, page 2 what it says with its second-language option
(CA4B) on. The Series 5 universal English chip has 55 prompts (28 s) on page 1 and 21 (26 s) on
page 2.

### Downloading speed dials (`.S94`)

A speed dial file has a 168-byte header that starts `00 35 03 00 52 03` (bytes 4-5 = 850, the
table's unpacked length) with the rest zeros, then the packed table: 50 entries of 17 bytes, for
codes \*20 to \*69 in order.

| Bytes | Content |
|---|---|
| 0 | number of digits (0 = entry not used) |
| 1-11 | the digits, one per byte: 0-9, 11 = `*`, 12 = `#`; unused bytes 0 |
| 12 | initial rate in 5-cent units; 244 (`F4`) = charge what the rate file says |
| 13 | initial period |
| 14 | additional rate |
| 15 | additional period |
| 16 | rate category (1 = local; 0 for an unused entry) |

The table is packed the way rate files are: each run of zero bytes becomes `00 n` (at most
255 per pair).

1. Send `02 A3 03` (`06`), then the file's first 109 bytes as a data frame, with byte 16 set
   to 0 (PNM does that); `06`.
2. Send the packed table from byte 168 in blocks, exactly as for a rate file (`02 A3 03`, then
   the block; the last block ends `00 00`).
3. Store (`29`) and reload (`08`) as for a rate file. The table lies inside the part of battery
   RAM the options checksum (BFFE) covers. A phone that answers `0C` keeps the new speed dials
   in battery RAM, but they aren't saved in its EEPROM.

The phone places a speed dial call only when its options route **call type 17** (option
C261). With factory options it refuses them and plays an error prompt, so the phone needs an
options file that routes them.

In Configuration > Speed Dial Files, a file is either a list of codes (\*20-\*69) and numbers,
which the program turns into this layout, or an existing PNM `.S94` file sent as it is.

### Downloading a program (firmware update)

PNM's "Download Program File" sends a program file (`.V94`, the extension PNM Plus and
ELCOMPILER use), which updates the phone's firmware. This program checks the file's contents,
not its name. A program file is not a ROM dump (`.bin`): a dump is the whole 64 KB EPROM, and it
is never sent over the phone line.

| Header bytes | Content |
|---|---|
| 2 | `02`: a program |
| 5 | `80` (required by the firmware) |
| 8-9 | model code: `LP` (Series 5), `KX` (KX-5502), `TP` or `BL`. PNM refuses a file for another model |
| 10-15 | version digits, for example `050404`. The firmware refuses a major version (`05`) other than its own |
| 16 | kept as it is (PNM zeroes it for every other kind of file) |

The header is 168 bytes and PNM sends the first 109. The packed body from byte 168 unpacks to
36,608 bytes in two parts:

1. **4 KB** that go to battery RAM at 38000. They carry the file's own loader. Once the second
   part has begun, the firmware jumps into the loader at offset 100h after every block. The
   loader must hand each block back and install the program at the end.
2. **7F00h bytes** for the low RAM at 20100-27FFF. Together with the first 256 bytes, they make a
   32 KB program laid out like the lower half of the EPROM. It carries `PCM 05.xx.xx` at 98h,
   `ELCOTEL,` at B6h, the ROM's trampoline at 7FEAh and a word sum at 7FFEh.

Steps:

1. Send `02 A3 03` (`06`), then the 109-byte header frame (`06`; `1B` means the phone doesn't take
   it). For a phone running 05.01.07 to 05.02.02, PNM first writes the phone's own version
   digits into bytes 10-15.
2. Send the body in blocks, as for a rate file. Once the second part has begun, the phone runs the
   file's loader at the end of each block.3. No store command follows. When the phone starts again, it checks the program (the
   `ELCOTEL,` mark, the word sum and the major version) and runs it in place of the EPROM's
   lower half. A program for 05.02.03 or later must also pass three page checks. A program
   that fails is marked bad, the phone raises alarm 14 ("Bad downloaded program") and keeps
   running from its EPROM. Read the software version on the next call to see which one runs.

Sent whole, a full file is 31 blocks and takes about nine minutes at modem speed. The phone holds the line
the whole time. It hangs up only if the line stops feeding it loop current for 64 seconds.

**How this program sends a program in pieces.** A whole-file download fails on a bad line: one
damaged frame and the phone goes silent, keeps the line for 30 seconds and the next call starts
over. Files with the stand-in layout (made with ELCOMPILER or the Elcotel emulator, for phones
running 05.04.04 or 05.09.00) are therefore sent differently. The file's own loader isn't used.

1. Send the header as above, then one block: a first part holding only this program's receiver
   (`phone/receiver.asm`, 553 bytes) at 100h, and one byte of the second part. The phone runs the
   receiver at the end of that block, before anything is written to the program memory.
2. The receiver checks itself (a damaged copy hands the block back to the firmware), opens the
   program memory for writing (latch bit 4), and answers `06 52 58`.
3. The program then goes in packets, each ended by a CRC-16 (CCITT, FFFFh start, high byte first)
   and told apart by a pause on the line. `W off.lo off.hi data` writes data (zero runs packed as
   `00 n`) at 20000+off. `C off.lo off.hi n.lo n.hi` returns the CRC of that much program memory.
   `E` restarts the phone. Each answer is `06` and the packet's CRC, after which `C` adds the
   memory's CRC. A damaged packet is answered `15 15`, and the packet is sent again.
4. The 32 KB go in areas: 100h-FFFh, then 4 KB at a time, and the first 256 bytes (with the
   `ELCOTEL,` mark) last. Each area is checked first and skipped when it already holds the
   program, so a call cut short leaves the rest for the next call. An area that's written is
   checked again. Packets carry up to 256 bytes; after a failure they get smaller (down to 32).
5. `E` restarts the phone, and the firmware checks the program and runs it. With nothing whole
   for about 20 seconds the receiver restarts the phone by itself.

Only the first 4 seconds or so (the header and the receiver's block) still need a clean line. In
the Elcotel emulator, with as many damaged bytes as the real line had (about one in 1,500), the
program went in on the fourth call; with one byte in 500, the earlier calls failed before the
receiver started. A small program takes about a minute.

**What a file's own loader must do** (for files without the stand-in layout). The Elcotel
emulator worked out what a download needs to finish. The firmware enters the loader from inside
its receiver (A947), just after it stages and counts a block's last byte. The loader must go on
at the receiver's next step, its check for a full 1 KB staging buffer (A94D), with the receiver's
stack as it was. It also restores bank 25 through the ROM's 35CE.

**The program memory is write-protected.** A real board ignores writes to 20000-27FFF unless
latch bit 4 is set (the latch is at address 0005 while port A4 bit 0 is 1, and its copy is at
E019). The firmware sets the bit around its own writes there, but not for a download, so the
loader (or this program's receiver) has to.

**Tried on a real phone** (a Series 5 board with 05.09.00B, December 2026, over the built-in SIP
modem). With whole-file downloads, about one byte in 1,500 arrived damaged. Most calls failed
partway, and each failure held the line busy for 30 seconds. A stand-in loader that didn't set
latch bit 4 got the whole file in, but the phone came back on its own program with alarm 14.
With the bit set, the program was installed after a few redials. The piece-by-piece download
then installed `dial1234` on the real phone in 102 seconds, in the first call that got past the
logon. The line spoiled about a dozen packets on the way, and each was simply sent again.

The phone answers the password message 0.8 to 3.2 seconds after it, as it sets its clock first.
This program waits up to 8 seconds for that answer.

**Programs that don't answer calls.** A program made with an early ELCOMPILER can't be called, so
it can't be replaced from here either. Program Files and the call log warn about that. To go back
to the phone's own program, hold the program button while the phone starts.

Configuration > Program Files and `--program-info` check a file the way the phone will: the
header, the unpacked size, the loader and, for files with the stand-in layout, the start-up
check of the program inside. They also say how the file will be sent and about how long it takes.
A file with a problem isn't sent. The file on disk is never changed.

This program reads the phone's version first, sends the program last and ends the call.
### Still unknown

- The layout of the 507-byte data block (`25`).
- A call home from the real phone through the built-in SIP modem. It worked from the emulated
  phone through a stand-in SIP server, and the modem registers with the real provider. On
  December 12, 2026 the real phone (05.09.00B, just reset) took Set Call Home: host number and
  alarm bits written, alarms then 4 10 11 14 17. It refused to store them (`0C`), as a reset
  phone's options carry no signature. The emulated 05.09.00 board keeps them in battery RAM
  through a restart (with valid checksums, so no alarm 10 or 17), then raises alarm 4. A call
  home needs someone at the phone: a restart, the vault code, or keypad function 61. No command
  is known that makes a phone call home.
- Whether PNM Plus asked a calling phone anything more than this program does.
- How to send an options file (`.C94`). The firmware's dialing patterns (at B400) also come from
  one; they are empty on a factory board.
- Elcotel's own loader isn't available. This program's receiver uses addresses in the firmware's
  receiver, which is the same in 05.04.04 and 05.09.00. To phones running anything else, a file
  with the stand-in layout isn't sent.
- Which bits of port 60 hold the phone's line. Elcotel's program leaves the port at `A1` when idle.
- What header byte 16 of a program file selects (the checks at A79C), and what latch bit 5 maps
  for the page checks of programs for 05.02.03 and later.
- What Elcotel's own voice files hold beyond the branding form the firmware reads (see "Voice
  branding"): no real one has been seen. The app sends any that the phone's parser takes (see
  "Downloading voice files"). Branding hasn't been tried on a real phone yet.
- The phone's prompt language option (CA4B: second-language prompts from the voice ROM's second
  page) can't be changed remotely without an options file.
- The file formats for priority parsing, messages, rep/cards and registers & options, so those
  files aren't sent yet. PNM's speed dial header bytes beyond the first six are also unknown;
  they are sent as zeros, which the firmware accepts.
- KX-5502 differences: only Series 5 firmware was tested.

## Command line

```sh
payphone-manager --screenshot shot.png      # draw the window, save it as PNG, exit
payphone-manager --call-phone <phone number> [what...]
payphone-manager --call <COMx | host:port | sip> <dial string> <phone id> <password> [what...]
payphone-manager --answer <COMx | host:port | sip> [what...] # wait for one phone to call home
payphone-manager --test-sip                 # log in to the SIP server without a call
payphone-manager --program-info FILE.V94... # check program files the way the phone will
payphone-manager --voice-rom FILE.BIN [save] # list a voice chip image's prompts; save them as WAV
payphone-manager --make-branding REC.wav    # make a voice branding file (and a preview WAV) from a recording
payphone-manager --telemetry <number> <bypass code> <hear|on|off|play|erase> [recording.wav]
                                            # a remote voice telemetry call through the SIP modem
payphone-manager --telemetry-phone <phone number> <hear|on|off|play|erase> [recording.wav]
```

`--telemetry` makes one remote voice telemetry call (see "Remote voice telemetry") with the SIP
account from Modem Settings, or `SIP_ACCOUNT=<server[:port]>,<user>,<password>`.
`--telemetry-phone` calls a phone saved in the program, with its saved dial string and bypass
code, which is never printed.

`--call-phone` calls a phone saved in the program, with its saved ID, password and the modem
settings, and redials as they say. `--call` makes one call to any phone. Both work without the
window and print every byte except the password, which is useful for checking a modem and a phone.
What they read is printed, not saved in the database. `what` can be any of:

| Word | Does |
|---|---|
| `versions`, `status`, `counters` | the default set |
| `smdr`, `clock`, `ram`, `store` | the other queries and actions |
| `setclock` | set the phone's clock to this computer's time and read it back |
| `totalizer:1250.50` | set the totalizer and read it back |
| `clearalarms` | clear the phone's alarms |
| `linetest` | send frames the phone refuses until one arrives damaged, and say how many arrived whole; changes nothing |
| `raw:XX` | send command byte `XX` |
| `rates:FILE.R94` | download a rate file |
| `speed:FILE.S94` or `speed:20=5551234,21=*12#` | download speed dials and store them |
| `program:FILE.V94` | download a program (firmware update) file; it is checked first, and a file with the stand-in layout goes in checked pieces |
| `voice:FILE` | download a voice file, such as a branding file; it is checked first (see "Downloading voice files") |
| `callhome:5551234` or `callhome:5551234:3,4,18` | set the number the phone calls home to and the alarms that make it call (see "Calling home") |

With `--call-phone`, `rates`, `speed`, `program` and `voice` alone send the files assigned to the phone.

`--answer` waits for the modem to ring, answers, and logs on to the calling phone if a saved phone
has its station id as Phone ID (`ANSWER_AS=<station id>,<password>` answers for one that isn't
saved). Without `what` it reads `status` and `counters`. `--answer sip` waits on the built-in SIP
modem with the saved SIP account (or `SIP_ACCOUNT=<server[:port]>,<user>,<password>`), and
`ANSWER_SECS=n` stops waiting after n seconds.

With `sip`, the call uses the SIP account saved in Modem Settings. Environment variables
`MODEM_INIT` (init commands separated by `;`), `DIAL_CMD`, `CONNECT_SECS` and `ANI` adjust the call.
Every logon sets the phone's clock, as PNM does; `NOCLOCK=1` turns that off.

## Project layout

| Path | Contents |
|---|---|
| `src/main.rs` | start-up and the command line (`--screenshot`, `--call`, `--call-phone`, `--answer`...) |
| `src/app.rs` | main window: menus, toolbar, status bar, main/business/service/config menus, statistics, about |
| `src/model.rs` | the database (records, settings, sample data), saving and loading |
| `src/state.rs` | which windows are open and what they edit |
| `src/style.rs` | the classic grey look, child windows, list boxes, drawn icons |
| `src/nav.rs` | Navigation and Find A Phone |
| `src/details.rs` | customer, contract, site, phone, route and technician detail windows |
| `src/service.rs` | phone status and alarms, work orders, customer service, diagnostics, RAM image |
| `src/business.rs` | cost journal, commissions, rate and tax templates, account codes |
| `src/poll.rs` | poll lists, the scheduler, Dial Payphone |
| `src/config.rs` | configuration files, modem settings, macros, global changes, purge |
| `src/calls.rs` | turning commands into phone operations, the call queue, saving results |
| `src/link.rs` | the PNM session: serial/TCP/SIP connections, dialing, framing, decoding |
| `src/voice.rs` | voice chip images (the prompt index, the CVSD decoder, WAV files) and voice branding files (the CVSD encoder, the branding table) |
| `src/telemetry.rs` | remote voice telemetry calls: keying registers, listening, telling on from off |
| `src/sip/` | the built-in SIP modem: AT commands, SIP calls (digest login, RTP G.711 u-law), Bell 212A/103 software modem, plain voice calls with keypad tones |
| `phone/receiver.asm` | the Z180 source of the receiver sent ahead of a program; `link.rs` holds its bytes |

## Tests

```sh
cargo test
```

The tests cover:

- the logon and password encoding;
- decoding the status reply a factory-fresh stock board gives (alarms 4 and 10);
- naming call record types, including carrier access numbers;
- a full session against a pretend phone: versions, status, counters, call records, rate file
  download, store, wrong password and unknown commands;
- damaged and missing replies, a broken block of call records, setting the totalizer, clearing
  alarms, and which failed calls are worth a redial;
- downloads that arrive damaged, the line test, and which program files go in pieces;
- answering a call home: the ringing modem, the who-is-calling exchange (also when the phone
  misses the first question), finding the phone by station id, and a phone that isn't saved;
- setting where and when a phone calls home: the host number and alarm bits and the files that
  carry them;
- the built-in SIP modem taking a call through a stand-in SIP server: signing in to register,
  ringing, answering with its audio address, the caller hanging up, and unregistering;
- where a voice file goes by its header, which ones aren't sent, and how one is sent;
- reading a voice chip image's prompts (and a smaller dump's repeat), and turning them into WAV
  files;
- voice branding: the start addresses moved the way the phone moved them in the emulator, and a
  recording made into a branding file whose coded sound plays back as the recording;
- remote voice telemetry: the keypad tones' frequencies, telling sound from quiet, picking the
  value word out of an answer, and telling the same word from another;
- a program sent in pieces past damaged and lost packets, and a later call that only writes what's
  still missing;
- characters whose stop bit was left out;
- putting audio packets back in order;
- two software modems passing the logon bytes to each other in 8N1 at 1200 and 300 bit/s.

## Credits

- **Series 5 firmware 05.09.00** (05.09.00B on the real phone) is custom firmware made by the
  Telesfor payphone project, not by Elcotel:
  <https://telesfor.org/payphones/doku.php?id=smart>. Where this README names 05.09.00 addresses,
  routines or behaviour, they are from their firmware.

## License

No license has been chosen yet. Until one is added, all rights are reserved by the author.
