---
title: The incus storage pool
description: Why a copy-on-write pool starts VMs in seconds where incus's default dir pool takes minutes, and how to set one up.
weight: 7
---

# The incus storage pool

Every job gets a new VM, and incus creates that VM's disk from the base image in the storage pool
that `storage_pool` in `[incus]` names, or in incus's default pool. What the pool's driver can do
decides how long that takes.

## dir copies the whole image for every VM

incus's default driver, `dir`, keeps each disk as a plain file and cannot clone one. Every launch
copies the whole base image into a new disk before the VM boots:

| Image      | Copied per launch |
| ---------- | ----------------- |
| `ubuntu22` | 26 GiB            |
| `win25`    | 64 GiB            |

On a machine with an NVMe disk, one `ubuntu22` launch took about 5 minutes before the VM booted,
and two at once about 15 minutes each, as they share the disk. Each running job also takes the
image's full size on disk. `gh-runner up` says so at startup when its pool uses `dir`.

While it creates the disk, incus first unpacks the image in its image store,
`/var/lib/incus/images`, and then converts it into the pool, so a launch briefly writes the image
twice: about 130 GiB for `win25`. So that launches do not fill the disk, `gh-runner up` creates one
VM at a time in a `dir` pool, and starts a launch only while the filesystems of the pool and the
image store each have room for two copies of the image and 10 GiB more. A launch that does not fit
says why and is retried on a later poll, while its job waits. The room needed is an estimate from
the size of the image's archive, and a running job's own writes, other programs, or a second
`gh-runner up` can still fill the disk.

## A copy-on-write pool clones it

The `btrfs` and `zfs` drivers unpack an image once per pool, the first time a VM is launched from
it, and create each VM's disk as a clone of that copy. The clone takes seconds whatever the image's
size, and a job's disk stores only what the job writes.

## Creating a pool

incus creates the filesystem itself. Install its tools first: `btrfs-progs` for btrfs, or
`zfsutils-linux` for zfs.

{{< tabs group="pool" >}}
{{< tab name="loop" label="Loop file" >}}
```bash
# A btrfs filesystem in a 500 GiB file under /var/lib/incus/disks, on the disk incus lives on.
incus storage create gh-runner-cow btrfs size=500GiB
```
{{< /tab >}}
{{< tab name="partition" label="Partition" >}}
```bash
# incus formats the partition, and everything on it is lost.
incus storage create gh-runner-cow btrfs source=/dev/nvme0n1p4
```
{{< /tab >}}
{{< /tabs >}}

Replace `btrfs` with `zfs` for a zfs pool.

- **A loop file** needs no free partition, and grows later with
  `incus storage set gh-runner-cow size=800GiB`. Its writes go through a second filesystem, the one
  that holds the file, which costs some speed under heavy writes.
- **A partition** writes straight to the disk, but its size is fixed by the partition.

Then point the runners at it:

```toml
[incus]
storage_pool = "gh-runner-cow"
```

The images stay in incus's image store, `/var/lib/incus/images`, and need no copying: the first
launch in the new pool unpacks each one into it, and every later launch clones that copy.
`incus storage volume list gh-runner-cow type=image` shows the copies.

An old pool can only be deleted once nothing uses it: `incus storage show <pool>` lists its users
under `used_by`. incus's `default` pool usually stays, as the default profile and other instances
use it.

## When dir is enough

A machine that runs jobs rarely, a few a day, can keep `dir`: each job then waits a few minutes
longer to start, and the disk holds a copy of the image only while a job runs.
