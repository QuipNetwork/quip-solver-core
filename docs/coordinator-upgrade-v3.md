# Support protocol version 3 in a coordinator

Protocol version 3 adds the beta ladder fields to version 2.
It also lets a coordinator send a later `Configure`, which resets the ladder defaults.
It changes no other message, field, or rule.
A coordinator supports version 2 and version 3, and a solver speaks one version.
Use [the wire definition](../proto/quip/v1/miner.proto) and [the solver contract](../SPEC.md) for message details.

## Version selection

The solver states its version in `Hello.capabilities.protocol_version`.
The coordinator selects the session version from that value:

| `protocol_version` in `Hello` | Coordinator behavior |
| --- | --- |
| 2 | Send `Welcome { protocol_version: 2 }`. Run a version 2 session. |
| 3 | Send `Welcome { protocol_version: 3 }`. Run a version 3 session. |
| Any other value | Not supported. Send `Welcome { protocol_version: 3 }`. The solver then ends the session. |

No version before version 2 is supported.
A solver rejects a `Welcome` that has a different version from its own.
In that case, the solver sends `Fatal` with exit code 64 and exits with code 64.
The Rust constant `quip_protocol::session::COORDINATOR_PROTOCOL_VERSIONS` lists the two versions.

## Wire changes

Version 3 adds one message, one enum, and four fields.
A version 2 session must not carry them.

| Message and field | Number | Type | Meaning |
| --- | --- | --- | --- |
| `Configure.beta_range` | 6 | `BetaRange` | Session default for the ends of the beta ladder |
| `Configure.beta_schedule` | 7 | `BetaSchedule` | Session default for the shape of the beta ladder |
| `IsingProblem.beta_range` | 18 | `BetaRange` | Ends of the beta ladder for one model |
| `IsingProblem.beta_schedule` | 19 | `BetaSchedule` | Shape of the beta ladder for one model |

`BetaRange` has the doubles `hot`, field 1, and `cold`, field 2.
`BetaSchedule` has the values `BETA_SCHEDULE_UNSPECIFIED` = 0, `BETA_SCHEDULE_GEOMETRIC` = 1, and `BETA_SCHEDULE_LINEAR` = 2.

## Set the beta ladder

Set the ladder for the whole session in `Configure`, or for one model in `IsingProblem`.
A value on the model overrides the value from `Configure`.
The range and the schedule resolve separately.

```text
Configure {
  beta_range: { hot: 0.00874, cold: 2995.73 }
  beta_schedule: BETA_SCHEDULE_GEOMETRIC
}
```

```text
IsingProblem {
  beta_range: { hot: 0.5, cold: 4.0 }
}
```

Follow these rules:

- Send a range in which both ends are finite, `hot` is greater than 0, and `cold` is at least `hot`.
- Send `BETA_SCHEDULE_LINEAR` only to a solver that lists the feature `linear-schedule`.
- Send a new `Configure` to reset the session defaults. A field that the new `Configure` does not set returns to the solver default.
- Expect no `Ready` and no `JobRequest` for a later `Configure`. It changes the ladder defaults only, for the jobs and leases that follow it.
- Give the same range and schedule to models that must share one launch on a batching solver.

A solver answers an invalid value in this way:

| Where the invalid value is | Solver behavior |
| --- | --- |
| `IsingProblem` | Send `Reject` with `MALFORMED`. |
| `Configure` | Send `Fatal` with exit code 64 and end the session. |

## Version 2 sessions

A version 2 solver ignores the four fields, because its protobuf decoder does not know them.
The solver then derives each range from the coefficients and runs a geometric schedule.
The coordinator gets no error.
For this reason, the coordinator must check the session version before it relies on a ladder setting.
The coordinator must not send a later `Configure` in a version 2 session, because a version 2 solver starts the session again for each `Configure`.

## Removal of version 2

A later release removes version 2. That release is not scheduled.
