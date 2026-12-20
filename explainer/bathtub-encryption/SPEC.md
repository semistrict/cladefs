# SPEC: One key, one last sip

GOAL:    the viewer enjoys a polished comic performance and leaves knowing that cladefs encrypts data at
         rest, wraps the cell DEK in a cell KEK and then a tenant KEK in a KMS, and makes a tenant's own
         cells unreadable at rest when that tenant key is destroyed.
OUTPUT:  HyperFrames, 1920 x 1080, 30 fps, finished MP4; one photorealistic HeyGen Avatar IV presenter,
         not a real celebrity, with exact scripted speech and Leanne's female voice selected explicitly
         with the en-AU locale.
TIME:    50.88 s at 30 fps; final duration follows the generated avatar's 50.81 s narration, with no freeze
         or padding. Understated cocktail jazz from the HeyGen catalog, carved under the avatar's voice.
LOOK:    a real luxury high-rise hotel bathroom: white marble, polished brass, white bubbles and warm
         practical sconces, with floor-to-ceiling windows behind the bath and a city skyline far below.
         The original fictional actress sits left of centre in a modest opaque white one-piece bathing
         suit, fully covered by bubbles below the waist, holding one thin champagne flute. The camera is
         elevated 40 degrees and she looks up into the lens. Keep the right 38% calm enough for graphics.
         Overlay ink #FFFFFF; one brass accent #D7B56D; secondary #E8E3DC.
         Display sans-serif 700, 64-76 px; labels sans-serif 600, 40-44 px; file code 28-31 px. No colour
         filter or CSS grade on the footage. Graphics are flat typography, thin 3 px key/lock drawings and
         simple file cards, never cartoons or floating glass panels.
OBJECTS: `main.rs` as a small white file card with three lines of monospaced code; ciphertext as the same
         card with three lines of hex and a brass padlock; DEK, cell KEK and tenant KEK as three distinct
         brass key outlines; KMS as a rectangular labelled boundary; storage places named host memory,
         host disk, peer disks and bucket. Tenant 7's file opens at the end.
MOTION:  graphics enter with 10-16-frame power2.out wipes or 12-frame back.out(1.4) key turns; only one
         hero move per beat. The live-action presenter supplies continuous facial and hand motion. No
         digital camera move, no looping graphic idle, no drifting text.
SHOTS:   0-5.30 s: `main.rs` and "Your sandbox saved a file"; the presenter hooks the viewer.
         5.30-14.03 s: four storage labels appear; host memory stays plain while host disk, peer disks
         and the bucket are encrypted; "Encrypted before it is written".
         14.03-23.52 s: the key chain grows: cell DEK → cell KEK → tenant KEK in KMS.
         23.52-31.35 s: "One KMS call" becomes "No KMS? No start" and "No plaintext mode".
         31.35-44.15 s: tenant 42's KEK breaks; hosts forget its keys; a locked `main.rs` remains beside
         tenant 7's readable `app.py`.
         44.15-50.88 s: "One key gone" and "Its own cells unreadable at rest"; the final dismissive
         toast and sign-off; a legible AI-generated-presenter disclosure holds with the closing line.
SCRIPT:  "Let's talk about your file. Not the one in your hand; the one your sandbox just saved. Clade FS
         puts plain data in host memory, but before that file reaches the host's disk, a peer's disk, or
         the bucket, it's encrypted. The key hierarchy is simple. A cell DEK unlocks the data. A cell KEK
         locks the DEK. And your tenant KEK, kept in a KMS, locks that. Take the cell and clade FS asks
         the KMS once. No KMS? The host refuses to start. There is no plaintext mode. Now the fun part:
         shredding. Destroy tenant forty-two's KEK and tell every host to forget its keys. The copies
         don't vanish. They stay right there as ciphertext, unreadable, while tenant seven reads on. One
         key gone, and that tenant's own cells are unreadable at rest. Got it? Good. Now fuck off."
SOURCES: explainer/encryption/SPEC.md S1-S6 and its citations; CONTEXT.md "Cell", "Head", "Encryption";
         docs/operating-a-host.md "Encryption and shredding". Tenant IDs and `main.rs` are illustrative.
         The closing claim is scoped to the tenant's own cells at rest: forks into other tenants keep
         inherited keys, and versioned bucket KMS keys require old versions to expire.
BANNED:  a real celebrity's name, face or cloned voice; nudity or sexualised framing; cartoon critters;
         felt textures; dark void, glow, gradients, glass cards, purple grading, bullet lists, icons in
         circles, floating particles, three cards in a row, a logo docked in a corner, captions repeating
         every spoken word, any claim that shredding wipes memory instantly or deletes the ciphertext.
QA:      inspect the source photo for identity, modest framing, one intact glass and a usable graphics
         area; inspect avatar frames at the start, middle and end for face and hand stability; verify the
         script by transcription; inspect overlays at 2, 10, 24, 34, 45 and the final second; check the
         music carve; confirm the rendered MP4's duration, picture and audio.
