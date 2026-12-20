# Storylines: a photorealistic bathtub encryption explainer

The one idea: cladefs keeps a tenant's data encrypted wherever it rests, under a chain of keys ending
at the tenant KEK in a KMS; destroy that key and the tenant's own cells stay unreadable at rest while
other tenants read on. The worked example is tenant 42's sandbox saving `main.rs`, with tenant 7 beside
it. The presenter is an original fictional actress, not a real celebrity or a voice clone.

**Recommended: A, "One key, one last sip"**, because a single continuous performance makes the technical
chain feel like one confident explanation rather than a slideshow, and the shred earns the final toast.

## A. One key, one last sip (build)

- **Device and form:** a character works through one file in one continuous live-action medium-wide shot.
  The fictional presenter sits in a bubble-filled hotel bathtub, modestly dressed, holding champagne on
  the left; restrained white-and-brass graphics grow on the right, following `main.rs` from plaintext in
  memory to ciphertext at rest, up the three-key chain, then through the shred. The final toast lands on
  "one key gone".
- **First two seconds:** the presenter is already looking into the lens, raising the glass slightly as she
  says, "Let's talk about your file." A `main.rs` label appears beside her.
- **Beats:** a file saved → plaintext in memory but encrypted on every disk and in the bucket → cell DEK,
  cell KEK, tenant KEK in a KMS → no KMS means no start and no plaintext mode → destroy tenant 42's KEK
  and hosts forget its keys → ciphertext remains, tenant 7 reads on → final toast.
- **Look:** photorealistic art-deco hotel bathroom, white marble and polished brass, warm practical light;
  white sans-serif titles with one brass accent, no cartoon characters.
- **Sound:** Leanne's adult female voice selected with the explicit en-AU locale, quiet cocktail jazz
  carved under the speech, a soft lock click and a restrained glass-clink at the toast.

## B. Room service for ciphertext

- **Device and form:** object-to-object match cuts. A room-service tray carries `main.rs`; its cloche
  becomes a padlock, then three nested locked boxes, each opened by the next key. The presenter returns
  between objects to deliver the joke and the shred.
- **First two seconds:** a silver cloche lifts to reveal a glowing file card instead of food.
- **Beats:** file delivered → tray copied to three storage places → nested locks → outer key destroyed →
  every tray still full, every file unreadable → toast.
- **Look:** the same photorealistic bathroom plus a dark walnut service cart and silver serving ware.
- **Sound:** the same voice, tray rolls, cloche rings and lock clicks.

## C. Three keys walk into a bath (the bold one)

- **Device and form:** three personified golden keys sit on the marble rim like interview guests; the
  camera punches between each key's close-up and the presenter as each explains whom it locks. The tenant
  key's dramatic exit causes every file card to scramble.
- **First two seconds:** a key clears its throat and introduces itself as the cell DEK.
- **Beats:** DEK speaks → KEK interrupts → tenant KEK reveals the KMS → tenant KEK exits → ciphertext and
  toast.
- **Look:** photorealistic presenter with surreal but physically rendered brass props.
- **Sound:** the presenter plus three restrained character voices, key jingles and a final champagne pop.

Not built: B spends its best seconds on props rather than the key hierarchy; C adds three voices and
character continuity problems to a film whose clarity depends on one speaker.
