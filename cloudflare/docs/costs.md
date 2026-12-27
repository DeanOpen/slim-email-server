# What it costs

For one person, per month of 30 days, with prices from Cloudflare's pages on
27 December 2026, before tax. **Containers need Workers Paid: $5.** It includes the
amounts in the second column. If other Workers of yours use them too, add that.

| | Included | After that |
| --- | --- | --- |
| Container memory | 25 GiB-hours | $0.0000025 per GiB-second |
| Container disk | 200 GB-hours | $0.00000007 per GB-second |
| Container processor | 375 vCPU-minutes | $0.00002 per vCPU-second |
| Container traffic out | 1 TB (Europe, North America), 500 GB elsewhere | $0.025 to $0.05 per GB |
| Durable Object time | 400,000 GB-seconds | $12.50 per million |
| R2 storage | 10 GB | $0.0185 per GB (new accounts, from January 2027) |
| R2 writes and reads | 1 and 10 million | $4.50 and $0.36 per million |

The server uses the smallest container: 256 MiB, 2 GB disk, 1/16 processor.
Memory and disk are paid while it runs, the processor only when it works.

## Sleep: about $5 to $6

A look every 5 minutes is 8,640 a month. How long each takes is a guess until it
runs on Cloudflare; this is for 60 seconds.

- Looking: 8,640 × 60 s = 144 hours.
- Devices: 60 hours, for example 2 hours a day.
- Memory: 204 h × 0.25 = 51 GiB-h. 26 above the included: **$0.23**.
- Disk: 204 h × 2 = 408 GB-h. 208 above: **$0.05**.
- Processor: at the very most 204 h × 1/16 = 765 minutes. 390 above: **$0.47**.
  More likely it stays within the included.
- Durable Object: 204 h × 0.125 GB = 91,800 GB-s, included.
- R2: 2 GB stored, 280,000 writes, 2 million reads (a 120 MB database in 512 KB
  pieces), included.

Together **$5.28 to $5.75**. At 40 seconds a look and no devices, everything is
included and it is $5.00. An open app asks every few minutes and so keeps the
server awake longer.

## Instant: about $7 to $8

It runs all 720 hours.

- Memory: 180 GiB-h. 155 above: **$1.40**.
- Disk: 1,440 GB-h. 1,240 above: **$0.31**.
- Processor: at 1% to 3% of one, 432 to 1,296 minutes: **$0.07 to $1.11**. At the
  very most, 2,700 minutes: $2.79.
- Durable Object: even if awake all month, 324,000 GB-s, included.
- R2: up to one copy a minute. At 6 writes each, 259,200, included. If a very
  busy mailbox passes one million writes, R2 bills the next million whole: $4.50.

Together **$6.78 to $7.82**, at the very most about $9.50 without that extra.

## Keep it from growing

Set a spending limit or a billing notice in the Cloudflare dashboard. Choose a
larger `CHECK_MINUTES` for less. For a mailbox whose database is over about
500 MB, sleep mode spends its time fetching the database; use instant mode.

Sources: [Containers](https://developers.cloudflare.com/containers/platform/pricing/),
[Durable Objects](https://developers.cloudflare.com/durable-objects/platform/pricing/),
[R2](https://developers.cloudflare.com/r2/pricing/),
[Workers](https://developers.cloudflare.com/workers/platform/pricing/).
