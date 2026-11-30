# bump-eqoxide (fork of djhenry/eqoxide)
- Open PRs on thunderbump/bump-eqoxide only: `gh pr create --repo thunderbump/bump-eqoxide`. A hook now refuses T3's pull_request_create in this checkout because it has an upstream remote.
- Central Beads: /home/bump/Projects/beads, label project:bump-eqoxide.
- Headless is a fixed test instrument for servers we run, frozen at the Stack pin eb68b87 (central-yzof.4). Do not add headless features unless a server we run can exercise them and a journey uses them. Defects that today's journeys can reach may still be fixed, one small PR each.
- Checks for headless changes: scripts/check-headless-crates and the affected crate tests. Before opening a PR, also run the checks in CONTRIBUTING.md.
- Every handoff says whether the change alters what the client puts on the wire.
- Plans and worklogs: Operations, content/projects/bump-eqoxide/.
