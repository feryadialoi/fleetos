# Search old work

The person finds what an agent did or said, on any of their computers. Asked for by 兴来大人 on 2027-01-01.

## Requirements

- R-001: "Search" finds words in what was asked, said and reported, in the titles of work and the names of files
  changed. Results of tools are not searched.
  - AC-001: Given a task whose agent said a word once, when it is searched, then the task is found with that line.
- R-002: The last word counts from its first letters; capital letters and accents do not matter. Quotes ask for the
  words together. No text is an error.
  - AC-002: Given `"vou`, `*`, `a AND`, `-x` and an emoji, when each is searched, then there is an answer, also an
    empty one.
- R-003: The best come first, at most 50, each with its title, agent, folder, computer, day and the line that fits,
  with the found words marked. Choosing one opens the work at that line.
- R-004: Each joined computer that is connected is searched too. One that is not is named.
  - AC-003: Given two joined computers of which one is offline, when a word is searched, then the found of the other
    are there and the offline one is named.
- R-005: 100,000 events are searched in less than 100 ms. Work kept before this version is found too.
- R-006: Only the person searches: an agent must not read the work of others with it.
  - AC-004: Given an agent's call, when it searches, then it is refused.

## API

`search` (only the human): `{text, limit}` gives `{found: [{task, worker, title, project, at, seq, line: [[text, hit]]}]}`.
Web: `GET /api/search?q=` gives the same with `host`, and `missing: [label]`.
