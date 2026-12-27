# Idea for later: a small server near the lender

**Status: not started. To be explored.** Written down on 2026-12-27.

## The problem

The machine runs on the lender's PC, but its disk and its way to the internet are on the borrower's PC. When the two are far apart, every wait crosses that distance. Between two continents a round trip can take 180 ms, and most of that is the length of the cables. Nothing in the connection itself can change it.

## The idea

The borrower rents a small server close to the lender and runs the borrower's half of Spare Room there without a window:

- it holds the machine's disk;
- it is the machine's way to the internet;
- it can also be the borrower's own relay.

The borrower's PC then only shows the screen and sends the keyboard and mouse. In the background it can receive a copy of the disk.

## What it could bring

Estimates from reading the code and from measured round trips. None of this has been built or measured.

| | Now, far apart | With the server |
| --- | --- | --- |
| One flush | about 180 ms | about 10 ms |
| A block that is not in the lender's copy | about 180 ms | about 10 ms |
| The machine opens a web page near the lender | 5 round trips of 180 ms or more | 5 of about 10 to 20 ms |
| The machine downloads from the internet | no faster than the borrower's upload at home | the lender's download speed |
| A key press until the picture changes | about 180 ms | the same |

It also settles whether the two homes can reach each other: both only connect outward to the server, which has IPv4 and IPv6.

A server that only holds the disk would disappoint: with a kept copy, most waits of a start are the machine's network and not its disk. The internet exit has to move as well.

## What has to be decided first

1. **Who is trusted with the disk?** Today it is only on the borrower's PC. The company that rents out the server could read it, unless it is encrypted with a key that only the borrower and the running machine have.
2. **Whose internet address is used?** The machine's traffic would come from the server. The lender's address stays out of it, as now. Letting the machine use the lender's own line would be cheaper, but it breaks a promise of this program.
3. **What is the real disk?** Either the server's copy, with the borrower's PC as a backup, or the other way round. Two places that both believe they are right would damage the machine.
4. **Cost.** About 4 to 9 US dollars a month for a small server with 20 to 40 GB of disk and at least 1 TB of traffic (prices seen in December 2026). It only makes sense for longer loans.

## A first step to try

1. Make `spare-room-use` run without a window, controlled by settings and a second connection from the borrower's PC.
2. Put it on a rented server for an afternoon, with an ordinary Arch disk.
3. Compare a start, a package installation and a few web pages with the same machine served from home. `tests/by-hand/far.py` can imitate the distance.

If a start is not at least twice as fast, drop the idea.
