# Networking

A guest has a network by default, with no setup and no root on the host. It gets
the address `10.0.0.2`; the gateway and DNS server are at `10.0.0.1`.

```sh
amber run alpine:3 -- wget -qO- http://example.com
```

## Turn it off

```sh
amber run --no-net alpine:3 -- ip addr
AMBER_NET=none amber template alpine:3 ./offline
```

Copies of a template have a network only if the template was built with one.

## Forward a port

```sh
amber run -p 8080:80 nginx:alpine
```

`localhost:8080` on the host now reaches port 80 in the guest. Only the host can
connect. To let other machines in, name the address to listen on, `0.0.0.0` for all
of them: `-p 0.0.0.0:8080:80`.

Ports cannot be forwarded to a copy made by `exec` or `fork`.

## What a guest can reach

Guests can open TCP connections to public addresses. These are refused:

- the host itself, link-local addresses and cloud metadata services;
- private networks, unless `AMBER_NET_ALLOW_PRIVATE=1` is set.

DNS queries go to the first name server in the host's `/etc/resolv.conf`, or to
`1.1.1.1` if there is none.

## Limits

IPv6, UDP other than DNS, and ping beyond the gateway do not work.

## How it works

The guest sees an ordinary virtio network card. On the host, a small TCP/IP stack
inside the machine's own process answers it: every connection the guest opens
becomes a normal socket on the host. Both queues between the two are bounded, so
a guest cannot make the host use more memory by sending faster than it reads.

Another backend only has to implement the `NetBackend` trait in `amber-core`.
