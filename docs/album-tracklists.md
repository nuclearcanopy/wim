# album tracklists

why an album still lists every track with the server unreachable, and
how an album earns the `↓` marker. read this before touching
`src/tracklists.rs`, `browse::Fallback` or `search::rank_order`'s
category order.

## what is stored

`~/.cache/wim/tracklists/<digest>.ndjson`, one file per server, the
catalog's own `<digest>` (md5 of `username@base_url`). a header line
`{"wim_tracklists":1}`, then one album per line: `{"id","album",
"tracks":[{"id","title","artist"}]}`, tracks in album order, lines
sorted by album id so an unchanged store writes the same bytes. 0600
in a 0700 dir, written atomically, swept when its server is removed:
the catalog's rules (see `startup-cache.md`).

size: a 348-album library with ~12 tracks an album is ~300 KB.
`tracklists::tests::a_few_hundred_albums_stay_well_under_a_megabyte`
holds the line at 400 albums x 14 tracks.

## how it fills

- every `Client::get_album` answer records its tracklist, so opening
  an album, an artist page (which fetches every album) or a followed
  artist's discography all teach it.
- each catalog sync spawns a background prefill for albums with no
  tracklist yet: up to 500 a pass, through the same bounded pool as
  artist pages, bypassing the navigation cache so it cannot evict what
  the ui is reading. one prefill at a time.
- the in-memory store is flushed at the end of each prefill and at
  each sync. worst case, a tracklist learned in the last 45 s before
  quitting is refetched next launch.

songs are still not added to the search corpus (see `startup-cache.md`
for why); this is a separate store keyed by album.

## offline album pages

`browse::Fallback::for_item` prefers a cached tracklist for an album:
every track is listed, and the ones whose file is not on disk go into
`BrowseView::unavailable`. those rows draw at `theme::FAINT` and never
play: enter on one toasts instead, and `core::browse_session` skips
them in the tail. with no cached tracklist the old behavior stands
(only the album's downloaded songs).

## complete albums

the main loop recomputes, at most once a second and only when the
store's revision or a download changed, which albums have every track
on disk (`CacheIndex::cached_path`). their ids join `pinned_ids`, so
the results list marks them `↓` like a pinned song. album and song ids
never collide on navidrome, which is what lets them share the set.

## ranking: albums before songs

two rules in `search::rank_order`, both about category order only
(membership and the order within a category are untouched; the
`search_results_are_unchanged` counts did not move when they landed):

- exact score ties sort artists, albums, playlists, songs, videos.
  every row holding the query word as a whole word ties, and the
  downloaded songs merge into the corpus before the cached catalog, so
  corpus-order tie-breaking put a discography's songs above the artist
  and every album (row 185 of 204 for "bladee").
- albums always precede songs, even when a song outscores every album.

guards: `songs_loaded_first_do_not_bury_the_artist_and_albums`,
`albums_come_before_songs_even_when_songs_score_higher`.
