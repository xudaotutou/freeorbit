# FreeOrbit benchmark

5 run(s) excluded: the free tier answered 429 and the run never reached the task (environment, not harness).

Cost uses list prices $0.01/$0.04 per 1M tokens (a free tier reports $0, which would hide the comparison).

## Harness configuration

| config | runs | success | turns | in tok | out tok | cost/task | cost/solved | wall/task |
|---|---|---|---|---|---|---|---|---|
| default | 16 | 94% | 3.3 | 3648 | 195 | $0.000044 | $0.000047 | 20.7s |
| fixed30 | 15 | 73% | 7.0 | 16162 | 4707 | $0.000350 | $0.000477 | 85.9s |

Note: 1 run(s) ended `interrupted` because the model issued a broad `pkill -f` whose pattern matched the host's own argv (the task text is in it). Task success is still decided by the verifier.

## Per task

| task | default: ok / turns / tok / s | fixed30: ok / turns / tok / s |
|---|---|---|
| bugfix | 3/3 4 4129 19s | 2/2 3 3371 8s |
| fizzbuzz | 3/3 2 2492 12s | 2/2 2 2774 8s |
| long-wait | 3/3 4 3650 55s | 0/3 24 92635 396s |
| multi-file | 2/3 4 5637 11s | 3/3 3 3236 10s |
| parse-log | 2/2 4 5151 13s | 1/2 4 3857 12s |
| write-file | 2/2 2 1738 8s | 3/3 2 1804 5s |

## The polling tax (long-wait)

A 45 s build. The default arm lets the model wait in one call; the fixed30 arm caps every command at 30 s and asks it to poll.

| config | ok | turns | in tok | out tok | cost | wall |
|---|---|---|---|---|---|---|
| default | 3/3 | 3.7 | 3519 | 131 | $0.0000 | 55.0s |
| fixed30 | 0/3 | 24.3 | 69724 | 22911 | $0.0016 | 396.0s |

