---
id: doc-16
title: 'Per-tenant encryption at rest: tenant KEKs, cell KEKs, cell DEKs'
type: specification
created_date: '2026-11-14 18:32'
updated_date: '2026-12-24 00:00'
---
# Per-tenant encryption at rest: tenant KEKs, cell KEKs, cell DEKs

Every cell is encrypted at rest, always.
Its data is unreadable without a key only its tenant's KEK unwraps, in the bucket and on hosts' disks.
This document says how, and why it is so.
What an operator does (configuring a KMS, rotating, shredding) is in [operating.md](../operating.md#encryption-kms-backends-and-shredding); the words are those of the [glossary](../glossary.md).

## Goals

Three, and no more (the user, 2026-11-14):

1. **BYOK.**
   A tenant's root key, its KEK, lives in a KMS, possibly the tenant's own.
   cladefs gets the right to wrap and to unwrap, which the tenant can take away.
2. **Crypto-shredding.**
   Destroying a tenant's KEK leaves its data unreadable wherever it is: the bucket, its object versions and copies, hosts' disks.
3. **A bucket read by someone else tells nothing useful** of a tenant's data.

**Not a goal: keeping plaintext from a compromised host.**
The extent cache holds plaintext pages, as DAX needs: one copy, mapped into every VM's window.
Keeping the host blind takes encryption in the guest (`fscrypt`, say), and Linux turns DAX off for encrypted inodes.
A tenant may still encrypt in its guest, without DAX; that is not this design.

**No plaintext mode** (the user, 2026-11-15).
There is no opt-out, and a process that opens cells refuses to start with neither a KMS nor a master key (`cladefs_core::bucket::require_kms_on`).
An object that says it is in the clear is corrupt to every reader.
A clear mode was tried and removed: it made "this tenant has no KEK" mean "write in the clear", so a KMS that forgot a destroyed KEK would have had a shredded tenant's next cells written unencrypted ([A KMS that forgot a KEK](#a-kms-that-forgot-a-kek)).

**Trust.**
The host is trusted, and so is the KMS with the tenant's KEK.
The bucket is not trusted to keep data secret or to return what was written to it.
Someone who can write the bucket can still delete objects, and can change those that no key authenticates ([What stays in the clear](#what-stays-in-the-clear)).

## Keys

```
tenant KEK       in the KMS; wraps and unwraps there
  cell KEK       random; wrapped by the tenant KEK; kept in the cell's head
    cell DEK     random; wrapped by the cell KEK; kept in the cell's head
      subkeys    HKDF-SHA256(DEK, salt); the salt random per object or raw file, kept with it
```

Each level is a unit cladefs already has:

- **Cell DEK.**
  A cell has one writer at a time, and only it writes the cell's objects.
- **Cell KEK.**
  The cell is the unit of placement: a host taking one unwraps its KEK with one KMS call.
  It also scopes what a fork must rewrap ([Forks and shared versions](#forks-and-shared-versions)).
- **Tenant KEK.**
  The only key a KMS holds.
  BYOK and shredding act on it.

The wrapped KEKs and DEKs are in the cell's head, `<C>head` (`bucket_cell::layout::Record`, `bucket_cell::key_records`), so that the conditional write that takes a cell also gives it whatever key it lacks.
DEKs are wrapped with AES-KW under a key derived from the cell KEK and from the tenant, the cell and the generation: a wrapped DEK copied to another head, or relabelled, fails to unwrap.

**Why a subkey per object, from a random salt.**
Parts are encrypted with their index as nonce, so no two objects may share a subkey.
Deriving it from the object's key alone would trust that no two writers ever encrypt different bytes for one key.
One repeat gives away the XOR of both plaintexts and GCM's authentication key.
A salt drawn per object makes every subkey new wherever the object lands.

**Generations.**
KEKs and DEKs have generations, and every object names the cell and the generation of the DEK it is under.
New objects use the newest that the writer took the cell with; old data is not moved to a new one.
`keys::add_generation` adds a DEK generation; `keys::rotate` adds a cell KEK generation and rewraps every DEK in the head in one conditional update, the older KEK generations staying.
Neither stops the cell's writer, which goes on under the keys it took.
No command or control call reaches either function.
A KMS's own rotation of a tenant's KEK needs neither.

**Primitives.**
AES-256-GCM, HKDF-SHA256, HMAC-SHA256 and AES-KW come from aws-lc-rs (the user, 2026-11-14: already in the build, permissively licensed, hardware AES).
It has no XTS, so AES-256-XTS is built over RustCrypto's `aes` (`extent_keys::xts`).
A key in memory is a `Secret`: zeroed when dropped, and with no way to print, serialize or clone it.

## What is encrypted

Data is encrypted; the metadata beside it is authenticated alone (the user, 2026-11-14), so that the collector works with no key.
An object's trailer says which of three kinds it is (`extent_frame::Encryption`):

| Kind | Used for | Parts |
|---|---|---|
| `Encrypted` | segments, own extents, read evidence | compressed, then AES-256-GCM |
| `Sectors` | a raw file framed where it lies | AES-256-XTS sectors, each part tagged with HMAC-SHA256 cut to 128 bits |
| `Authenticated` | checkpoints | in the clear, each part tagged with GMAC |

In all three, the footer and the table are in the clear under an HMAC-SHA256 of a second subkey.
The CRC32C of every part is over its stored bytes, so a reader with no key still finds corruption.

**What binds a part to its place.**
Its associated data holds its index, encoding and lengths; the object's salt binds it to its object.
It is not bound to the object's key in the bucket: a segment's key can change after it was framed.
A whole object copied to another key is told by its footer, which names what it is.

**Read evidence** is encrypted under a DEK of the version's cell, which every fork of the version holds.
Each tenant reads and writes its own tenant's evidence alone.

### Raw files, and framing in place

The open segment and an own extent still being written are files read back by offset before they are framed, so they need a cipher that keeps lengths and allows random access: AES-256-XTS by 4096-byte sector, the tweak the sector's place in the file, the key derived from the DEK and a salt of the file's own (`local_cell::raw`).
They are encrypted so that shredding covers hosts' disks without counting on disk encryption (the user, 2026-11-14).
Writes are whole sectors, so none needs a read-modify-write.

- **The open segment's log** holds metadata, so it is authenticated, not encrypted.
  Each record's MAC covers its offset, so a record moved within the log, or taken from another, is refused.
  The log's header names the DEK and holds the salt: recovery needs both.
- **An own extent's raw file** never outlives its process.
  Its salt is in memory alone, and leftovers are removed when the cell opens.
  Its sectors may be written more than once under one key and tweak, which shows someone holding several copies of the host's disk which sectors changed, as full disk encryption does.
  A segment's sectors are written once.

A raw file whose data would hardly compress, or of a cell that frames without compressing, becomes its object where it lies, as `Sectors`: only its tail is written.
Framing by copy instead wrote a sandbox workload's bytes 1.90 times over, against 1.21 in place, with a budget of 1.5, and its slowest framing took 1,094 ms against 129 ms (ubu1, 2026-11-15).

- The part tag is an HMAC, not a GMAC: a part may be tagged more than once under the same index, and a repeated GMAC nonce gives away the authentication key.
- XTS alone does not detect tampering, so an object's part is checked against its tag before it is decrypted.
  A host reading its own raw files goes by sector and checks no tag, so that it can punch freed sectors out of them.
- No object mixes XTS and GCM parts.

Parts compressed ahead of framing are held as plaintext, in memory alone.
Encrypting them at that point would need the object's subkeys drawn before its framing starts, and would keep nothing from the host that it does not hold already.

### Swap

A daemon that governs its memory has the host's kernel swap out cold memory: its cached pages and its VMs' RAM, all of it decrypted.
So such a host may swap to zram, which is memory, and to nothing else: its daemon refuses to start, by name, beside a swap device or file that isn't zram, or a zram that writes back to a disk (`governor::swap`).
On a disk that data would outlive its VMs and the host's boot, and no shredding would reach it.

An encrypted swap device is refused too.
Its key is none of a tenant's, so shredding wouldn't reach what it holds before the key goes, and the daemon can't tell a random key made at each boot from one kept beside the disk.

A daemon given its memory's size asks for no swapping and checks nothing: its host's swap is the operator's to keep off disks.

### What stays in the clear

- **Authenticated:** footers, tables, checkpoints (an ephemeral cell's too) and logs.
  They show extent IDs, sizes, and what commits wrote and freed.
- **Not authenticated by any key:** heads, epoch states, references, collector leases, reader pins, the bucket's `events`, `metadata.json` and the registry; on a host, a cell directory's description.
  They show tenant and cell IDs, the fork tree, capacities, hosts and times.

A guest's file names, inodes and directories are data inside extents, so encrypted.

Someone who can write the bucket can therefore mislead the collector, or change a head.
They can delete objects anyway.
What they must not get is a forged object read as a cell's own, and a reader holding any key refuses an object under a key it lacks, whatever the head says (`extent_frame::Keys::encrypted`).
Only a reader holding no key at all, as the collector's marking is, takes an object on its CRCs.

### Copies outside the bucket

- **The cell directory and the part cache** hold stored bytes, encrypted already.
- **A peer** asked for a part gives the stored bytes, checked by the asker against the tail it holds.
- **A backup peer** (Peer WAL) holds the writer's log records as framed, data encrypted, and no key.
- **Memory** holds plaintext: the extent cache, DAX windows, unpacked parts.
  A VM's RAM moved between hosts goes under the peers' mutual TLS, and in the clear where `[peers].insecure_disable_mtls` turns TLS off.
- **An ephemeral cell** is encrypted as any other.
  Its local checkpoint keeps its wrapped keys.

## Who holds which key

| Process | Keys | For how long |
|---|---|---|
| The extent daemon, for an open cell | the cell's KEK, its DEKs, those it inherits | until the cell closes, or its keys are forgotten |
| The extent daemon, for a version it reads | the DEKs of the version's cell and its ancestors | the same |
| The extent daemon, under the bucket KMS | the master keys; each tenant's KEK in use | the process's life; 60 s, then read again |
| The collector (`cladefs-gc`) | none | |
| `cladefs-gc --rotate-master-key` | the master keys, and each tenant's KEK as it is rewrapped | the run |
| A backup peer, a VM process | none | |

**A taking calls the KMS once.**
The unwrapped cell KEK is kept for that taking alone (`bucket_cell::keys::CachingKms`), and zeroed once the last user of it drops.
So taking a cell always asks the KMS, and a revocation stops the next one even on a host that was told nothing.
A cell the host has just made asks for nothing.

**The collector holds no key**, because it copies nothing: a writer compacts its own cell, by relocation, under the keys it holds.
A collector that compacted would need every tenant's KEK.

## Forks and shared versions

A child reads its ancestors' objects, which are under their DEKs.
**A fork rewraps those DEKs under the child's cell KEK** and keeps them in the child's head (the user, 2026-11-14).
So:

- opening the child needs neither another cell's KEK nor another tenant's KMS;
- **shredding a parent leaves its children what they inherited**, as deleting it does;
- a version shared with other tenants works the same way.
  Its owner shredding it stops new forks and breaks none.

The rewrapped keys name both the child and the ancestor, so one copied to another head fails.

**The keys are ready before the child is made** (`keys::inheriting`).
A fork whose tenant, or whose parent's, is refused fails with nothing written; the child's first head then holds its KEK, its first DEK and what it inherits.

**Cell KEKs are wrapped ahead of time.**
A new cell needs a KEK that only the KMS can wrap, and a fork must not wait for one.
A host keeps a pool of wrapped cell KEKs per tenant and refills it in batches, off the fork's path (`keys::Pooling`).
A tenant's pool is dropped as soon as its KEK is refused, so a revocation stops new cells at once rather than after a timeout; a key from the pool that ends up unused is dropped, never put back.
The bucket KMS needs no pool: it wraps on the host.

## Shredding

Shredding destroys a key, not data.
Objects stay until the collector deletes them, unreadable.

- **A tenant:** its KEK is destroyed in its KMS, or, under [the bucket KMS](#the-bucket-kms), replaced by a tombstone.
  Every cell KEK it wrapped, in every version of every head, unwraps no more.
  `ShredTenant` refuses the default tenant.
- **A cell:** its wrapped KEKs are taken out of its head, which is marked shredded, in one conditional update (`keys::shred`).
  Nothing its writer uploads after that counts, as a write counts only once the head is read again and found unshredded, and nobody takes the cell again.

### What hosts do

Destroying a key does nothing to a host already holding what it unwrapped.
A host **forgets** a tenant or a cell (`cladefs_core::bucket::forget_on`): it zeroes the keys its readers share, drops fetched parts and the tenant's pool, halts its open cells (`EACCES`), and evicts their extents from the extent cache.
The keys go first, so that a read in flight can't bring plaintext back after the eviction.

It does so when:

- **the bucket's `events` says so.**
  Shredding a cell, or a tenant under the bucket KMS, publishes an event there, which every extent daemon polls every 20 s.
  Shredded tenants stay listed for good.
  A cell's event may be trimmed before a daemon reads it, so a daemon that finds a gap reads the heads of the cells it holds;
- **its KMS says so**, refusing the tenant at any call: revoked, destroyed or unknown;
- **it is told to**, by `ForgetTenantKeys`.
  A KEK destroyed in an external KMS publishes nothing, so every host is told; or `cladefs-gc --delete-tenant` publishes the event and deletes the tenant's cells.

### What it does not guarantee

- **Older object versions.**
  A cell's shredding, and a tenant's under the bucket KMS, overwrite an object.
  A bucket that keeps noncurrent versions keeps the wrapped key too, and it unwraps while the key above it lives.
  Such a bucket needs a lifecycle rule that expires them, and the shredding is final once they are gone.
  A KEK destroyed in an external KMS needs no rule.
- **Forks.**
  What a child inherited stays readable by the child, and its pages stay in the extent cache of a host where it is open.
- **A halted cell's raw files.**
  The subkeys of its open raw files stay in memory until the cell closes.
- **Plaintext the guest already has**, in its own memory or copied elsewhere.
- **An undo.**
  A KMS with a waiting period before it destroys a key can cancel within it, and the data is then readable again.

## A KMS that forgot a KEK

A KMS that deleted a key answers as for one it never had: AWS KMS with `NotFoundException` once the waiting period is over, OpenBao with a 404.
The two can't be told apart at the KMS, and nothing needs them to be.
**Both refuse the tenant** (`kms::Error::NoSuchTenant`), for opening a cell and for making one, as a destroyed KEK does.

A marker per tenant in the bucket, saying it once had a KEK, was how the two were told apart while a tenant without one was written in the clear.
It went with the clear mode.

The bucket KMS is the exception, because it makes a KEK for a tenant that has none.
That is why it leaves a tombstone.
A KEK object deleted by hand, with no tombstone, is made anew at the tenant's next cell, and what the old KEK wrapped is lost.

### Which refusals condemn a tenant

Forgetting a tenant halts all its VMs, so only an answer about the tenant's KEK itself does it:

| Answer | What the host does |
|---|---|
| Revoked, destroyed, no such KEK | refuses the tenant and forgets its keys, until the KMS answers a call for it again |
| One version of the KEK disabled or gone | refuses the cells whose KEK that version wrapped |
| Not authentic, an unknown master key, another bucket's key | refuses the call |
| Anything else: network, throttling, the host's own credentials, a service disabled | an I/O error; retried where the KMS says it may pass |

Each backend maps its KMS's errors to these.
The mapping leans towards the I/O error: an expired host token read as a revocation would halt every tenant on the host at once.

## The bucket KMS

A host with no `[kms].url` and a **master key** keeps each tenant's KEK in the bucket, wrapped by the master key, and makes it on the tenant's first use (the user, 2026-11-15).
It is the default because it needs no setup per tenant.
It is not BYOK.
A reader of the bucket finds every KEK there, wrapped by a key it lacks, so the third goal holds while the master key stays out of the bucket.

**One KMS per host.**
A host works on its home bucket, whose cells are all under one KMS.
The bucket's registry entry may pin which: a KMS's URL, or a master key's ID.
A host configured otherwise refuses to start, as it would write cells the other hosts can't open.

**Objects.**
`tenants/<tenant>/kek` holds the KEK under AES-KW, bound to a header naming the tenant, the KEK's ID and the master key's; or, for a shredded tenant, a tombstone (`extent_keys::kms::bucket`).
A key that a KEK wrapped names the tenant, the KEK and the bucket.
One from another bucket is refused as that, never as destroyed, so a mistaken call can't condemn a tenant.

- **Made once.**
  The object is create-only: of hosts racing to make a tenant's KEK, one wins and the others take its key.
  Only a wrap makes one.
  An unwrap that finds none says destroyed.
- **Read again every 60 s** (`bucket_kms::FRESH_FOR`).
  That bounds how long a host that missed the event goes on serving a shredded tenant's new openings, at one request a minute per tenant.
- **A bucket that fails** the request is an I/O error, never a revocation.

**Master keys.**
A host may hold several, newest first: the newest wraps, any unwraps.
Each is known by an ID, the first 8 bytes of a SHA-256 of it, which is all that is written, logged or said of it.
A malformed key is named by its place in the list, never by what it holds.

**Rotating the master key** rewraps the KEK objects.
The KEKs stay the same, so nothing below them changes.
The order matters:

1. **Every host gets the new key first, beside the old.**
   A host with the old one alone refuses each tenant as soon as its object is rewrapped.
2. **`cladefs-gc --rotate-master-key`** rewraps each object by a conditional update.
   If it could open them all, it records the new key's ID in the registry entry.
   If not, it names those it left, and fails.
3. **Then hosts drop the old key.**
   Dropped earlier, it takes with it every tenant not yet rewrapped.

The old key still opens noncurrent versions of KEK objects.
Rotating and then destroying it is therefore the other way to finish a shredding in a bucket that keeps versions.

**Shredding needs no master key**: a tombstone holds none.
So `cladefsctl shred-tenant --bucket` works from a machine that could not read the data.

## What reloads

Adding a tenant with a key of its own, or a master key, must not restart a host's daemon, which would drain its VMs.
`ReloadKms` reads two files again: the key overrides (`keys=FILE`) of the KMS's URL, and the master key file.
A reload applies whole or not at all, one at a time, and refuses (`EBUSY`) what would lose data in use:

- **Renaming the KEK of a tenant that has cells.**
  Their KEKs are wrapped under the old name, which an unwrap checks, and nothing rewraps them.
  A deleted cell counts until the collector removes it, as its head keeps its wrapped keys.
  What a fork that failed once it had a KEK leaves counts until it is shredded, as the collector never removes that head.
  A deleted head with no keys doesn't count: one is left by a making that failed before it had a KEK, as when the tenant's own was not to be had, and that tenant can still be given one.
- **Dropping a master key** that the registry records, or that a tenant's KEK object is under.
  The host makes no KEK object between that check and the swap, so that none is made under the dropped key unseen.
  This holds for one host only; another may still wrap under the old key, which is why a rotation gives every host the new one first.

A reload is per host, so every host needs one.
Everything else is read at the start: the KMS's URL, the files' paths, `CLADEFS_MASTER_KEY`, and credentials, except an OpenBao token kept in a file.

## Real KMSes: what they share

A backend does two things, wrap 32 bytes and unwrap them (`extent_keys::kms::Kms`).
The user chose OpenBao, AWS KMS and Google Cloud KMS on 2026-11-14; Azure Key Vault came later.
`local://` keeps KEKs in files and is for tests.

- **Naming.**
  The URL's `key` template turns a tenant's ID into its KEK's name.
  It must contain `{tenant}`, or every tenant would share one KEK and shredding one would shred all.
  The overrides file names the KEKs of tenants that bring their own.
- **A wrapped key is bound to its tenant and its KEK.**
  A header before the KMS's ciphertext names the KEK, and one that is not the tenant's is refused without asking the KMS.
  The KMS binds the tenant too, so that two tenants whose overrides name one KEK can't unwrap each other's keys.
- **A URL from the registry is not trusted.**
  Whoever can write the registry would choose where the host sends its credentials and its cells' keys.
  Such a URL may name no file of the host's, and only the hosts, projects and accounts the host's own configuration allows (`kms::trust`).
- **No redirect is followed**: it would carry a key to a place nobody configured.
- **Calls are bounded and retried.**
  Each has a timeout, so that a silent KMS fails an opening rather than holding it.
  Throttling and server errors are retried with growing waits (`kms::retry`; AWS's SDK has its own).
- **Buffers.**
  cladefs zeroes its own copies of keys.
  Those inside the HTTP clients and AWS's SDK are out of its reach.
- **Rotation in the KMS** needs nothing of cladefs, as each ciphertext names the version that made it.
  That version must stay enabled: nothing moves old cells to a new one.

## Real KMSes: AWS KMS

`extent_keys::kms::aws`, tested against the local-kms emulator, not AWS itself.

- **Calls.**
  `Encrypt` and `Decrypt` on a symmetric key, with the encryption context `cladefs-tenant` = the tenant's ID in base 32.
  `Decrypt` names the key, so that a ciphertext made under another key with the same context is refused.
  `GenerateDataKey` is not used: cell KEKs are made on the host for every backend alike.
- **Permissions.**
  `kms:Encrypt` and `kms:Decrypt`, no more.
  A condition on `kms:EncryptionContext:cladefs-tenant` ties a key to one tenant.
  A key in another account needs both its own key policy and cladefs's IAM policy to allow the calls, and is named by its ARN.
- **Deletion** waits 7 to 30 days.
  The key reads as destroyed from the moment it is scheduled.
  Cancelling leaves it disabled, which reads as revoked, until it is enabled.
  After the wait AWS answers `NotFoundException`.

| AWS answers | Read as |
|---|---|
| `NotFoundException` | no such KEK |
| `AccessDeniedException`, `DisabledException` | revoked |
| `KMSInvalidStateException`, pending deletion | destroyed |
| `KMSInvalidStateException`, any other state | revoked |
| `InvalidCiphertextException`, `IncorrectKeyException` | not authentic |
| anything else | an I/O error |

AWS says which invalid state it is only in the error's message, which the mapping reads.
Imported key material that was deleted reads as revoked, not destroyed: the tenant may import it again.

## Real KMSes: OpenBao

`extent_keys::kms::openbao`, over the Transit engine, tested against OpenBao 2.7.
Vault is left out for its licence (BSL; OpenBao is MPL-2.0).

- **Keys** are `aes256-gcm96` or `chacha20-poly1305`, which take associated data: the wrapped key's header.
  It is sent as `context` too, so derived keys work.
- **Permissions.**
  `update` on `encrypt/NAME` and `decrypt/NAME`, `read` on `keys/NAME`, and `auth/token/lookup-self`, which the `default` policy has.
  **Never `create` on `encrypt/NAME`**: Transit then makes a missing key on its first use, so a deleted KEK would come back as a new one.
- **The token** is read from its file again when OpenBao answers 403, so an agent can renew it.
- **`openbao://` is not encrypted** and sends the token and the keys in the clear: for loopback or a trusted network alone.
  `openbaos://` is TLS.

OpenBao answers 403 for a missing right, for a missing key the token may not create, and for a bad token.
So a 403 is followed by a read of the key, then by a look-up of the token itself:

| OpenBao answers | Read as |
|---|---|
| 403, and the key is missing | wrapping: no such KEK; unwrapping: destroyed |
| 403, and the key is readable or the token is valid | revoked |
| 403, and the token is refused | an I/O error: cladefs's own token has failed |
| the key is soft-deleted | revoked |
| the version is below `min_decryption_version` | that version disabled |
| the version is below `min_available_version` | that version gone |
| authentication failed, an invalid ciphertext, a version too new | not authentic |
| no such mount, sealed, anything else | an I/O error |

A mount the token has no rights to reads as revoked, whether or not it exists: OpenBao checks the token first.

## Real KMSes: Google Cloud KMS

`extent_keys::kms::gcp`, over the REST API, its error mapping taken from the service's own answers (2026-11-15).

- **Calls.**
  `encrypt` and `decrypt` on a symmetric key, the tenant bound as associated data, with CRC32Cs checked both ways.
  A checksum that failed in transit is retried.
- **Permissions.**
  `roles/cloudkms.cryptoKeyEncrypterDecrypter` on each tenant's key.
- **Credentials** are found as for the bucket (Application Default Credentials).
  Google's own KMS crate was not taken: it adds a stack of its own for two calls, and a second way to find credentials.
- **Changes of state are slow**: disabling, enabling or destroying a version took from a few seconds to about two minutes to show (2026-11-15).
  A revocation is not instant.
- **Destroying an old version shreds the cells it wrapped.**
  Ciphertexts stay under the version that made them.

| Cloud KMS answers | Read as |
|---|---|
| `NOT_FOUND` for the key (a missing key ring says the same) | no such KEK |
| `NOT_FOUND` for anything else | an I/O error |
| `PERMISSION_DENIED`, by IAM or with no reason given | revoked |
| `PERMISSION_DENIED` for another reason: service or billing disabled, VPC Service Controls, quota project, scope | an I/O error |
| `FAILED_PRECONDITION` wrapping: the primary version disabled | revoked |
| `FAILED_PRECONDITION` wrapping: destroyed, or scheduled to be | destroyed |
| `FAILED_PRECONDITION` unwrapping | that version disabled, or gone |
| `INVALID_ARGUMENT` unwrapping | not authentic |
| `UNAUTHENTICATED`, anything else | an I/O error |

A wrong key ring in the URL therefore reads as every tenant having no KEK: check the URL first.

## Real KMSes: Azure Key Vault

`extent_keys::kms::azure`, for Key Vault and Managed HSM.
Its error mapping is from Azure's documentation, not checked against the service.

- **Calls.**
  `wrapKey` and `unwrapKey`, with RSA-OAEP-256, or with AES key wrap on a Managed HSM.
  They take no associated data, so the tenant's ID is wrapped together with the key and checked when it is unwrapped.
- **Versions.**
  The wrapped key records the version that wrapped it, and is unwrapped under that one.
- **Permissions.**
  `wrapKey` and `unwrapKey`, which the role `Key Vault Crypto Service Encryption User` grants.
- **Vault hosts** must be under Azure's own Key Vault domains, as the host's token is sent there.

| Key Vault answers | Read as |
|---|---|
| 404, the key not found | wrapping: no such KEK; unwrapping: that version gone |
| 403, the key disabled, revoked or expired | wrapping: revoked; unwrapping: that version disabled |
| 403, the key deleted or purged | wrapping: revoked; unwrapping: that version gone |
| any other 403: access or network rules | an I/O error |
| 400 unwrapping | not authentic |
| anything else | an I/O error |

So **taking away cladefs's access does not revoke a tenant on Azure**: Key Vault answers 403 for the network's rules too, and the two are not told apart.
New openings fail, but cells already open stay open.
A tenant revokes by disabling its key.
An unwrap then condemns that version alone; a host forgets the tenant at its next wrap for it.
