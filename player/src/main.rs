use std::{
    fmt,
    io::{BufWriter, Stdout, Write, stdout},
    path::{Path, PathBuf},
    rc::Rc, sync::Arc
};

use clap::{Parser, Subcommand};
use crossterm::{
    event::{self, EventStream, KeyCode, KeyModifiers},
    terminal
};
use futures_util::StreamExt;
use nucleo_matcher::pattern::Pattern;
use rand::{rand_core::UnwrapErr, rngs::SysRng, RngExt};
use ratatui::{
    Frame, Terminal, backend::CrosstermBackend, layout::{Constraint, Direction, Layout, Rect}, style::{Color, Style}, symbols, text::{Line, Text}, widgets::{
        Block, Borders, LineGauge, List, ListItem, ListState, Paragraph, Scrollbar, ScrollbarState, Tabs, Wrap
    }
};
use serde_json::json;
use tokio_util::codec::LinesCodecError;

use scanner::{
    SongsDb, db_key::DbKey, metadata::{AlbumWithMetadata, DbKeyWithAggregate, TrackYoke}
};
use crate::{
    mpv::MpvClient,
};

mod mpv;

#[derive(Parser)]
#[command(author, version, about, long_about = None)]
struct Args {
    #[command(subcommand)]
    command: Option<Subcommands>,
}

#[derive(Subcommand)]
enum Subcommands {
    Scan { dir: PathBuf },
    Metadata { file: PathBuf },
    Albums,
}

#[derive(Default)]
enum BottomBar {
    #[default]
    Playback,
    Search {
        query: String,
        matcher: nucleo_matcher::Matcher,
    },
}

#[derive(Default, Clone, Copy)]
enum Focused {
    #[default]
    Window,
    Tracks,
}

#[derive(Default, Clone, Copy)]
#[repr(usize)]
enum Tab {
    #[default]
    Albums,
    Artists,
    AlbumArtists,
    Years
}

impl Tab {
    const TITLES: [&'static str; 4] = ["Albums", "Artists", "Album Artists", "Years"];

    pub fn next(&mut self) {
        match self {
            Tab::Albums => *self = Tab::Artists,
            Tab::Artists => *self = Tab::AlbumArtists,
            Tab::AlbumArtists => *self = Tab::Years,
            Tab::Years => *self = Tab::Albums
        }
    }

    pub fn prev(&mut self) {
        match self {
            Tab::AlbumArtists => *self = Tab::Artists,
            Tab::Artists => *self = Tab::Albums,
            Tab::Albums => *self = Tab::Years,
            Tab::Years => *self = Tab::AlbumArtists,
        }
    }
}

struct ListWithScrollbar<T> {
    list_state: ListState,
    scrollbar_state: ScrollbarState,
    items: Vec<(T, u32)>,
    items_filtered: Vec<(T, u32)>,
}

impl<T> ListWithScrollbar<T> {
    pub fn with_items(items: Vec<(T, u32)>) -> ListWithScrollbar<T> {
        ListWithScrollbar {
            list_state: ListState::default(),
            scrollbar_state: ScrollbarState::new(items.len()),
            items_filtered: Vec::new(),
            items,
        }
    }

    pub fn next(&mut self) {
        let i = match self.list_state.selected() {
            Some(i) => {
                let l = if self.items_filtered.is_empty() {
                    self.items.len()
                } else {
                    self.items_filtered.len()
                };
                if i >= l - 1 {
                    self.scrollbar_state.first();
                    0
                } else {
                    self.scrollbar_state.next();
                    i + 1
                }
            }
            None => 0,
        };
        self.list_state.select(Some(i));
    }

    pub fn previous(&mut self) {
        let i = match self.list_state.selected() {
            Some(i) => {
                let l = if self.items_filtered.is_empty() {
                    self.items.len()
                } else {
                    self.items_filtered.len()
                };
                if i == 0 {
                    self.scrollbar_state.last();
                    l - 1
                } else {
                    self.scrollbar_state.prev();
                    i - 1
                }
            }
            None => 0,
        };
        self.list_state.select(Some(i));
    }

    pub fn select(&mut self, index: Option<usize>) {
        self.list_state.select(index);

        if let Some(i) = index {
            self.scrollbar_state = self.scrollbar_state.position(i);
        }
    }

    pub fn first(&mut self) {
        self.list_state.select(Some(0));
        self.scrollbar_state.first();
    }

    pub fn last(&mut self) {
        self.list_state.select(Some(self.items.len() - 1));
        self.scrollbar_state.last();
    }

    pub fn selected(&self) -> Option<usize> {
        self.list_state.selected()
    }

    pub fn unselect(&mut self) {
        self.list_state.select(None);
        self.scrollbar_state = self.scrollbar_state.position(0);
    }

    pub fn new_items(&mut self, items: Vec<(T, u32)>) {
        assert!(self.items_filtered.is_empty());
        self.items = items;
        self.scrollbar_state = ScrollbarState::new(self.items.len()).position(0);
        self.list_state.select(None);
    }

    pub fn ui(
        &mut self,
        frame: &mut Frame,
        rect: Rect,
        list_fn: impl FnMut(&(T, u32)) -> ListItem,
        title: &'static str,
    ) {
        let list: Vec<ListItem> = if self.items_filtered.is_empty() {
            self.items.iter().map(list_fn).collect()
        } else {
            self.items_filtered.iter().map(list_fn).collect()
        };
        frame.render_stateful_widget(
            List::new(list)
                .block(Block::default().title(title).borders(Borders::ALL))
                .highlight_symbol(">> "),
            rect,
            &mut self.list_state,
        );
        frame.render_stateful_widget(
            Scrollbar::default()
                .begin_symbol(None)
                .end_symbol(None)
                .track_symbol(None)
                .thumb_symbol("▐"),
            rect,
            &mut self.scrollbar_state,
        );
    }

    pub fn items(&self) -> &[(T, u32)] {
        if self.items_filtered.is_empty() {
            &self.items
        } else {
            &self.items_filtered
        }
    }

    pub fn get_selected(&self) -> Option<&T> {
        self.selected()
            .and_then(|s| self.items().get(s).map(|s| &s.0))
    }
}

impl<T: Ord> ListWithScrollbar<T> {
    pub fn clear_filter(&mut self) {
        if !self.items_filtered.is_empty() {
            let pos = self.index_raw().unwrap_or_default();
            self.list_state.select(Some(pos));
            self.scrollbar_state = self
                .scrollbar_state
                .content_length(self.items.len())
                .position(pos);
            self.items_filtered.clear();
        }
    }

    pub fn index_raw(&self) -> Option<usize> {
        if self.items_filtered.is_empty() {
            self.list_state.selected()
        } else {
            self.list_state.selected().and_then(|selected| {
                self.items
                    .binary_search_by(|a| a.0.cmp(&self.items_filtered[selected].0))
                    .ok()
            })
        }
    }
}

impl<T: AsRef<str> + Clone> ListWithScrollbar<T> {
    pub fn search(&mut self, matcher: &mut nucleo_matcher::Matcher, query: &str) {
        let pattern = Pattern::parse(
            query,
            nucleo_matcher::pattern::CaseMatching::Ignore,
            nucleo_matcher::pattern::Normalization::Smart,
        );

        self.items_filtered = pattern.match_list(self.items.iter().map(|e| e.0.clone()), matcher);
        self.scrollbar_state = ScrollbarState::new(self.items_filtered.len());
    }
}

struct AppLayout {
    pub list_layout: Rc<[Rect]>,
    pub tab_list_split: Rc<[Rect]>,
    pub art_split: Rc<[Rect]>,
    pub art_info_split: Rc<[Rect]>,
}

impl AppLayout {
    fn new(area: Rect) -> Self {
        let list_layout = Layout::new(
            Direction::Vertical,
            [Constraint::Min(0), Constraint::Length(1)],
        )
        .split(area);

        let half_split = Layout::new(
            Direction::Horizontal,
            [Constraint::Ratio(1, 2), Constraint::Ratio(1, 2)],
        )
        .split(list_layout[0]);

        let tab_list_split = Layout::new(
            Direction::Vertical,
            [Constraint::Length(3), Constraint::Min(0)],  
        )
        .split(half_split[0]);

        let art_split = Layout::new(
            Direction::Vertical,
            [Constraint::Ratio(1, 2), Constraint::Ratio(1, 2)],
        )
        .split(half_split[1]);

        let art_info_split = Layout::new(
            if art_split[1].width > art_split[1].height * 2 {
                Direction::Horizontal
            } else {
                Direction::Vertical
            },
            [Constraint::Ratio(1, 2), Constraint::Ratio(1, 2)],
        )
        .split(art_split[1]);

        Self {
            list_layout,
            tab_list_split,
            art_split,
            art_info_split,
        }
    }
}

struct ListManager {
    tab: Tab,
    albums: ListWithScrollbar<AlbumWithMetadata>,
    artists: ListWithScrollbar<DbKeyWithAggregate>,
    album_artists: ListWithScrollbar<DbKeyWithAggregate>,
    years: ListWithScrollbar<DbKeyWithAggregate>,
    tracks: ListWithScrollbar<TrackYoke>,
}

impl ListManager {  
    fn left_first(&mut self)  {
        match self.tab {
            Tab::Albums => self.albums.first(),
            Tab::Artists => self.artists.first(),
            Tab::AlbumArtists => self.album_artists.first(),
            Tab::Years => self.years.first(),
        }
    }

    fn left_last(&mut self)  {
        match self.tab {
            Tab::Albums => self.albums.last(),
            Tab::Artists => self.artists.last(),
            Tab::AlbumArtists => self.album_artists.last(),
            Tab::Years => self.years.last(),
        }
    }

    fn left_select(&mut self, index: Option<usize>)  {
        match self.tab {
            Tab::Albums => self.albums.select(index),
            Tab::Artists => self.artists.select(index),
            Tab::AlbumArtists => self.album_artists.select(index),
            Tab::Years => self.years.select(index),
        }
    }

    fn left_items_len(&self) -> usize  {
        match self.tab {
            Tab::Albums => self.albums.items().len(),
            Tab::Artists => self.artists.items().len(),
            Tab::AlbumArtists => self.album_artists.items().len(),
            Tab::Years => self.years.items().len()
        }
    }

    fn left_next(&mut self)  {
        match self.tab {
            Tab::Albums => self.albums.next(),
            Tab::Artists => self.artists.next(),
            Tab::AlbumArtists => self.album_artists.next(),
            Tab::Years => self.years.next(),
        }
    }

    fn left_previous(&mut self)  {
        match self.tab {
            Tab::Albums => self.albums.previous(),
            Tab::Artists => self.artists.previous(),
            Tab::AlbumArtists => self.album_artists.previous(),
            Tab::Years => self.years.previous(),
        }
    }

    fn left_clear_filter(&mut self)  {
        match self.tab {
            Tab::Albums => self.albums.clear_filter(),
            Tab::Artists => self.artists.clear_filter(),
            Tab::AlbumArtists => self.album_artists.clear_filter(),
            Tab::Years => self.years.clear_filter(),
        }
    }

    fn left_search(&mut self, matcher: &mut nucleo_matcher::Matcher, query: &str)  {
        match self.tab {
            Tab::Albums => self.albums.search(matcher, query),
            Tab::Artists => self.artists.search(matcher, query),
            Tab::AlbumArtists => self.album_artists.search(matcher, query),
            Tab::Years => self.years.search(matcher, query),
        }
    }

    fn left_ui(
        &mut self,
        frame: &mut Frame,
        rect: Rect,
        albums_list_fn: impl FnMut(&(AlbumWithMetadata, u32)) -> ListItem,
        artists_list_fn: impl FnMut(&(DbKeyWithAggregate, u32)) -> ListItem,
        album_artists_list_fn: impl FnMut(&(DbKeyWithAggregate, u32)) -> ListItem,
        years_list_fn: impl FnMut(&(DbKeyWithAggregate, u32)) -> ListItem,
        title: &'static str,
    ) {
        match self.tab {
            Tab::Albums => self.albums.ui(frame, rect, albums_list_fn, title),
            Tab::Artists => self.artists.ui(frame, rect, artists_list_fn, title),
            Tab::AlbumArtists => self.album_artists.ui(frame, rect, album_artists_list_fn, title),
            Tab::Years => self.years.ui(frame, rect, years_list_fn, title),
        }
    }

    fn right_first(&mut self)  {
        self.tracks.first()
    }

    fn right_last(&mut self)  {
        self.tracks.last()
    }

    fn right_select(&mut self, index: Option<usize>)  {
        self.tracks.select(index)
    }

    fn right_items_len(&self) -> usize  {
        self.tracks.items().len()
    }

    fn right_next(&mut self)  {
        self.tracks.next()
    }

    fn right_previous(&mut self)  {
        self.tracks.previous()
    }

    fn right_index_raw(&self) -> Option<usize> {
        self.tracks.index_raw()
    }

    fn right_unselect(&mut self) {
        self.tracks.unselect()
    }

    fn right_clear_filter(&mut self)  {
        self.tracks.clear_filter()
    }

    fn right_search(&mut self, matcher: &mut nucleo_matcher::Matcher, query: &str)  {
        self.tracks.search(matcher, query)
    }

    fn right_refresh(&mut self, db: &SongsDb) {
        match self.tab {
            Tab::Albums => {
                if let Some(left_selected) = self.albums.get_selected() {
                    self.tracks.new_items(
                        db
                            .get_album(left_selected.db_prefix())
                            .unwrap()
                            .map(|a| (a.unwrap(), 0))
                            .collect()
                    );
                }
            }
            Tab::Artists => {
                if let Some(left_selected) = self.artists.get_selected() {
                    self.tracks.new_items(
                        db
                            .get_artist(left_selected.db_prefix())
                            .unwrap()
                            .map(|a| (a.unwrap(), 0))
                            .collect()
                    );
                }
            }
            Tab::AlbumArtists => {
                if let Some(left_selected) = self.album_artists.get_selected() {
                    self.tracks.new_items(
                        db
                            .get_album_artist(left_selected.db_prefix())
                            .unwrap()
                            .map(|a| (a.unwrap(), 0))
                            .collect()
                    );
                }
            }
            Tab::Years => {
                if let Some(left_selected) = self.years.get_selected() {
                    self.tracks.new_items(
                        db
                            .get_year(left_selected.db_prefix())
                            .unwrap()
                            .map(|a| (a.unwrap(), 0))
                            .collect()
                    );
                }
            }
        }
    }

    fn right_ui(
        &mut self,
        frame: &mut Frame,
        rect: Rect,
        track_list_fn: impl FnMut(&(TrackYoke, u32)) -> ListItem,
        title: &'static str,
    ) {
        self.tracks.ui(frame, rect, track_list_fn, title)
    }
}

struct App {
    db: SongsDb,
    mpv: MpvClient,
    shuffle: bool,
    bottom_bar: BottomBar,
    lists: ListManager,
    focused: Focused,
    terminal: Terminal<CrosstermBackend<Stdout>>,
    current_track_info: Option<TrackYoke>,
    mpv_size: Rect,
}

impl App {
    async fn new(db: SongsDb) -> Result<Self, LinesCodecError> {
        let mpv = MpvClient::new().await?;

        let mut albums: ListWithScrollbar<AlbumWithMetadata> =
            ListWithScrollbar::with_items(db.albums().unwrap().map(|e| (e.unwrap(), 0)).collect());
        albums.select(Some(0));
        let mut artists: ListWithScrollbar<DbKeyWithAggregate> =
            ListWithScrollbar::with_items(db.artists().unwrap().map(|e| (e.unwrap(), 0)).collect());
        artists.select(Some(0));
        let mut album_artists: ListWithScrollbar<DbKeyWithAggregate> =
            ListWithScrollbar::with_items(db.album_artists().unwrap().map(|e| (e.unwrap(), 0)).collect());
        album_artists.select(Some(0));
        let mut years: ListWithScrollbar<DbKeyWithAggregate> =
            ListWithScrollbar::with_items(db.years().unwrap().map(|e| (e.unwrap(), 0)).collect());
        years.select(Some(0));

        let tracks: ListWithScrollbar<TrackYoke> = ListWithScrollbar::with_items(
            db.get_album(albums.items()[0].0.db_prefix())
                .unwrap()
                .map(|a| (a.unwrap(), 0))
                .collect(),
        );

        Ok(Self {
            db,
            mpv,
            shuffle: false,
            bottom_bar: BottomBar::default(),
            focused: Focused::default(),
            lists: ListManager {
            tab: Tab::default(),
                albums,
                artists,
                album_artists,
                tracks,
                years
            },
            terminal: ratatui::init(),
            current_track_info: None,
            mpv_size: Rect::ZERO,
        })
    }
}

impl App {
    pub async fn handle_input(&mut self, event: crossterm::event::Event) -> bool {
        match event {
            crossterm::event::Event::Key(key) => match &mut self.bottom_bar {
                BottomBar::Playback => match key {
                    event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code: KeyCode::Char('q'),
                        ..
                    } | event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code: KeyCode::Char('c'),
                        modifiers: KeyModifiers::CONTROL,
                        ..
                    } => return true,
                    event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code: KeyCode::PageUp,
                        ..
                    }
                    | event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code: KeyCode::Right,
                        modifiers: KeyModifiers::SHIFT,
                        ..
                    } => {
                        self.mpv
                            .command(vec![json!("seek"), json!("10")])
                            .await
                            .unwrap()
                            .unwrap();
                    }
                    event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code: KeyCode::PageDown,
                        ..
                    }
                    | event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code: KeyCode::Left,
                        modifiers: KeyModifiers::SHIFT,
                        ..
                    } => {
                        self.mpv
                            .command(vec![json!("seek"), json!("-10")])
                            .await
                            .unwrap()
                            .unwrap();
                    }
                    event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code: KeyCode::Up,
                        modifiers: KeyModifiers::SHIFT,
                        ..
                    } => {
                        self.mpv
                            .command(vec![json!("seek"), json!("60")])
                            .await
                            .unwrap()
                            .unwrap();
                    }
                    event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code: KeyCode::Down,
                        modifiers: KeyModifiers::SHIFT,
                        ..
                    } => {
                        self.mpv
                            .command(vec![json!("seek"), json!("-60")])
                            .await
                            .unwrap()
                            .unwrap();
                    }
                    event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code: KeyCode::Tab,
                        modifiers: KeyModifiers::SHIFT,
                        ..
                    } => {
                        self.lists.tab.prev();
                        self.refresh_tracks_list();
                    }
                    event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code: KeyCode::Tab,
                        ..
                    } => {
                        self.lists.tab.next();
                        self.refresh_tracks_list();
                    }
                    event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code: KeyCode::Char('/'),
                        ..
                    } => {
                        self.bottom_bar = BottomBar::Search {
                            query: String::new(),
                            matcher: nucleo_matcher::Matcher::default(),
                        };
                        match self.focused {
                            Focused::Window => {
                                self.lists.left_first();
                                self.refresh_tracks_list();
                            }
                            Focused::Tracks => self.lists.right_first(),
                        }
                    }
                    event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code: KeyCode::Char('g'),
                        ..
                    } => match self.focused {
                        Focused::Window => {
                            self.lists.left_first();
                            self.refresh_tracks_list();
                        }
                        Focused::Tracks => self.lists.right_first(),
                    },
                    event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code: KeyCode::Char('G'),
                        ..
                    } => match self.focused {
                        Focused::Window => {
                            self.lists.left_last();
                            self.refresh_tracks_list();
                        }
                        Focused::Tracks => self.lists.right_last(),
                    },
                    event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code: KeyCode::Char('r'),
                        ..
                    } => {
                        self.focused = Focused::Tracks;

                        let mut rng = UnwrapErr(&mut SysRng);

                        self.lists
                            .left_select(Some(rng.random_range(0..self.lists.left_items_len())));
                        self.refresh_tracks_list();
                        self.lists.right_select(Some(
                            rng.random_range(0..self.lists.right_items_len()),
                        ));
                    }
                    event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code: KeyCode::Down | KeyCode::Char('j'),
                        ..
                    } => match self.focused {
                        Focused::Window => {
                            self.lists.left_next();
                            self.refresh_tracks_list();
                        }
                        Focused::Tracks => self.lists.right_next(),
                    },
                    event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code: KeyCode::Up | KeyCode::Char('k'),
                        ..
                    } => match self.focused {
                        Focused::Window => {
                            self.lists.left_previous();
                            self.refresh_tracks_list();
                        }
                        Focused::Tracks => self.lists.right_previous(),
                    },
                    event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code:
                            KeyCode::Left | KeyCode::Right | KeyCode::Char('h') | KeyCode::Char('l'),
                        ..
                    } => match self.focused {
                        Focused::Window => {
                            self.focused = Focused::Tracks;
                            self.lists.right_first();
                        }
                        Focused::Tracks => {
                            self.focused = Focused::Window;
                            self.lists.right_unselect();
                        }
                    },
                    event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code: KeyCode::Char(' '),
                        ..
                    } => {
                        self.mpv
                            .command(vec![json!("cycle"), json!("pause")])
                            .await
                            .unwrap()
                            .unwrap();
                    }
                    event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code: KeyCode::Char('L'),
                        ..
                    } => {
                        self.mpv
                            .command(vec![json!("set_property"), json!("loop-file"), json!("inf")])
                            .await
                            .unwrap()
                            .unwrap();
                    }
                    event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code: KeyCode::Char('S'),
                        ..
                    } => {
                        if !self.shuffle {
                            self.mpv
                                .command(vec![json!("playlist-shuffle")])
                                .await
                                .unwrap()
                                .unwrap();
                        } else {                            
                            self.mpv
                                .command(vec![json!("playlist-unshuffle")])
                                .await
                                .unwrap()
                                .unwrap();
                        }

                        self.shuffle = !self.shuffle;
                    }
                    event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code: KeyCode::Char('>'),
                        ..
                    } => {
                        self.mpv
                            .command(vec![json!("playlist_next"), json!("weak")])
                            .await
                            .unwrap()
                            .unwrap();
                    }
                    event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code: KeyCode::Char('<'),
                        ..
                    } => {
                        self.mpv
                            .command(vec![json!("playlist_prev"), json!("weak")])
                            .await
                            .unwrap()
                            .unwrap();
                    }
                    event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code: KeyCode::Char('c'),
                        ..
                    } => {
                        self.terminal.clear().unwrap();
                        self.mpv
                            .command(vec![json!("cycle"), json!("vo-chafa-pixel-mode")])
                            .await
                            .unwrap()
                            .unwrap();
                    }
                    event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code: KeyCode::Enter,
                        ..
                    } => {
                        self.play().await;
                    }
                    _ => {}
                },
                BottomBar::Search { query: q, matcher } => match key {
                    event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code: KeyCode::Esc,
                        ..
                    } => match self.focused {
                        Focused::Window => {
                            self.lists.left_clear_filter();
                            self.bottom_bar = BottomBar::Playback;
                        }
                        Focused::Tracks => {
                            self.lists.right_clear_filter();
                            self.bottom_bar = BottomBar::Playback;
                        }
                    },
                    event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code: KeyCode::Char('h'),
                        modifiers: KeyModifiers::CONTROL,
                        ..
                    } => {
                        q.drain(q.rfind(' ').unwrap_or_default()..);
                        match self.focused {
                            Focused::Window => {
                                self.lists.left_search(matcher, q);
                                self.refresh_tracks_list();
                            }
                            Focused::Tracks => self.lists.right_search(matcher, q),
                        }
                    }
                    event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code: KeyCode::Char(c),
                        ..
                    } => {
                        q.push(c);
                        match self.focused {
                            Focused::Window => {
                                self.lists.left_search(matcher, q);
                                self.refresh_tracks_list();
                            }
                            Focused::Tracks => self.lists.right_search(matcher, q),
                        }
                    }
                    event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code: KeyCode::Backspace,
                        modifiers,
                        ..
                    } => {
                        if modifiers.contains(KeyModifiers::CONTROL) {
                            q.drain(q.rfind(' ').unwrap_or_default()..);
                        } else {
                            q.pop();
                        }
                        match self.focused {
                            Focused::Window => {
                                self.lists.left_search(matcher, q);
                                self.refresh_tracks_list();
                            }
                            Focused::Tracks => self.lists.right_search(matcher, q),
                        }
                    }
                    event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code: KeyCode::Down,
                        ..
                    } => match self.focused {
                        Focused::Window => {
                            self.lists.left_next();
                            self.refresh_tracks_list()
                        }
                        Focused::Tracks => self.lists.right_next(),
                    },
                    event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code: KeyCode::Up,
                        ..
                    } => match self.focused {
                        Focused::Window => {
                            self.lists.left_previous();
                            self.refresh_tracks_list();
                        }
                        Focused::Tracks => self.lists.right_previous(),
                    },
                    event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code: KeyCode::Left | KeyCode::Right,
                        ..
                    } => {
                        q.clear();
                        match self.focused {
                            Focused::Window => {
                                self.focused = Focused::Tracks;
                                self.lists.left_clear_filter();
                                self.lists.right_select(Some(0));
                                self.lists.right_search(matcher, q);
                            }
                            Focused::Tracks => {
                                self.focused = Focused::Window;
                                self.lists.right_clear_filter();
                                self.lists.right_unselect();
                                self.lists.left_search(matcher, q);
                            }
                        }
                    }
                    event::KeyEvent {
                        kind: event::KeyEventKind::Press,
                        code: KeyCode::Enter,
                        ..
                    } => {
                        self.play().await;
                    }
                    _ => {}
                },
            },
            event::Event::Resize(width, height) => {
                let layout = AppLayout::new(Rect {
                    x: 0,
                    y: 0,
                    width,
                    height,
                });

                let img_area = layout.art_info_split[0];
                if img_area != self.mpv_size {
                    self.mpv_size = img_area;

                    let mut window_size = terminal::window_size().unwrap_or(terminal::WindowSize {
                        rows: 0,
                        columns: 0,
                        width: 0,
                        height: 0,
                    });

                    let cell_width = window_size.width as f64 / window_size.columns as f64;
                    let cell_height = window_size.height as f64 / window_size.rows as f64;

                    window_size = terminal::WindowSize {
                        rows: img_area.height,
                        columns: img_area.width,
                        width: (cell_width * img_area.width as f64) as u16,
                        height: (cell_height * img_area.height as f64) as u16,
                    };

                    self.mpv
                        .change_size(img_area.as_position(), window_size)
                        .await
                        .unwrap();
                }
            }
            _ => {}
        }
        false
    }

    pub fn refresh_tracks_list(&mut self) {
        self.lists.right_refresh(&self.db);
    }

    pub fn draw(&mut self) {
        self.terminal
            .draw(|frame| {
                let AppLayout {
                    list_layout,
                    tab_list_split,
                    art_split,
                    art_info_split,
                } = AppLayout::new(frame.area());

                match &self.bottom_bar {
                    BottomBar::Playback => {
                        let player_layout = Layout::new(
                            Direction::Horizontal,
                            [Constraint::Min(0), Constraint::Length(9)],
                        )
                        .split(list_layout[1]);
                        let time_pos = self.mpv.time_pos();
                        let time_remaining = self.mpv.time_remaining();
                        let pause = self.mpv.paused();

                        let at_mins = (time_pos % (60 * 60)) / 60;
                        let at_secs = time_pos % 60;

                        let remaining_mins = (time_remaining % (60 * 60)) / 60;
                        let remaining_secs = time_remaining % 60;

                        let len = (time_pos + time_remaining) as f64;
                        if len > 0.0 {
                            frame.render_widget(
                                LineGauge::default()
                                    .ratio(time_pos as f64 / len)
                                    .filled_style(
                                        Style::default()
                                            .fg(ratatui::style::Color::Blue)
                                            .bg(ratatui::style::Color::Reset),
                                    )
                                    .filled_symbol(symbols::line::THICK_HORIZONTAL)
                                    .label(format!(
                                        " {} {:02}:{:02}",
                                        if pause { "󰏤" } else { "󰐊" },
                                        at_mins,
                                        at_secs
                                    )),
                                player_layout[0],
                            );
                        }
                        frame.render_widget(
                            Paragraph::new(format!(" {:02}:{:02} {}", remaining_mins, remaining_secs, if self.shuffle {  "󰒝" } else { "" })),
                            player_layout[1],
                        );
                    }
                    BottomBar::Search { query: q, .. } => {
                        let search_layout = Layout::new(
                            Direction::Horizontal,
                            [Constraint::Length(2), Constraint::Min(0)],
                        )
                        .split(list_layout[1]);
                        frame.render_widget(Paragraph::new("/ "), search_layout[0]);
                        frame.render_widget(Paragraph::new(q.as_str()), search_layout[1]);
                    }
                }
                self.lists.left_ui(
                    frame,
                    tab_list_split[1],
                    |(e, _)| {
                        let mut text = Text::default();
                        let album_metadata = e.album_metadata();
                        text.push_line(album_metadata.release_name.as_ref());
                        text.push_line(Line::styled(
                            format!(
                                "{}",
                                album_metadata.album_artist_name.as_ref(),
                            ),
                            Style::default().fg(Color::DarkGray)
                        ));
                        text.push_line(Line::styled(
                            format!(
                                "{} | {}",
                                album_metadata.aggregate_metadata,
                                album_metadata.date
                            ),
                            Style::default().fg(Color::DarkGray)
                        ));
                        ListItem::new(text)
                    },
                    |(e, _)| {
                        let mut text = Text::default();
                        let aggregate_metadata = e.aggregate_metadata();
                        text.push_line(e.db_prefix().as_ref());
                        text.push_line(Line::styled(
                            format!(
                                "{}",
                                aggregate_metadata
                            ),
                            Style::default().fg(Color::DarkGray)
                        ));
                        ListItem::new(text)
                    },
                    |(e, _)| {
                        let mut text = Text::default();
                        let aggregate_metadata = e.aggregate_metadata();
                        text.push_line(e.db_prefix().as_ref());
                        text.push_line(Line::styled(
                            format!(
                                "{}",
                                aggregate_metadata
                            ),
                            Style::default().fg(Color::DarkGray)
                        ));
                        ListItem::new(text)
                    },
                    |(e, _)| {
                        let (DbKey::YearEntry { year } | DbKey::YearAlbumEntry { year, .. }) = e.db_prefix() else {
                            return ListItem::new("Not a year");
                        };
                        let mut text = Text::default();
                        let aggregate_metadata = e.aggregate_metadata();
                        text.push_line(year.to_string());
                        text.push_line(Line::styled(
                            format!(
                                "{}",
                                aggregate_metadata
                            ),
                            Style::default().fg(Color::DarkGray)
                        ));
                        ListItem::new(text)
                    },
                    "",
                );

                frame.render_widget(
                    Tabs::new(Tab::TITLES)
                        .select(self.lists.tab as usize)
                        .block(Block::default().borders(Borders::ALL)),
                    tab_list_split[0]
                );

                self.lists.right_ui(
                    frame,
                    art_split[0],
                    |a| {
                            let got = a.0.get();
                        let mut text = Text::default();
                        text.push_line(format!("{:>3}. {}", got.track_number.1, got.track_name));
                        text.push_line(Line::styled(
                            format!("     {} - {}", got.artist_name, got.album_metadata.release_name),
                            Style::default().fg(Color::DarkGray),
                        ));
                        let mut bottom_text = format!(
                            "     {}:{:02}",
                            got.duration
                                .map(|duration| duration.as_secs() / 60)
                                .unwrap_or(0),
                            got.duration
                                .map(|duration| duration.as_secs() % 60)
                                .unwrap_or(0),
                        );
                        if let Some(extension) = got.path.extension().and_then(|e| e.to_str()) {
                            fmt::Write::write_fmt(&mut bottom_text, format_args!(" | {}", extension)).unwrap();
                        }
                        if let Some(sample_rate) = got.sample_rate.map(|n| n.get()) && sample_rate > 44100 {
                            fmt::Write::write_fmt(&mut bottom_text, format_args!(" | {} kHz", sample_rate)).unwrap();
                        }
                        if let Some(bits_per_sample) = got.bits_per_sample.map(|n| n.get()) && bits_per_sample > 16 {
                            fmt::Write::write_fmt(&mut bottom_text, format_args!(" | {} bit", bits_per_sample)).unwrap();
                        }
                        text.push_line(Line::styled(
                            bottom_text,
                            Style::default().fg(Color::DarkGray),
                        ));
                        ListItem::new(text)
                    },
                    "Tracks",
                );

                frame.render_widget(
                    Paragraph::new(if let Some(ref track_meta) = self.current_track_info {
                        let track_meta = track_meta.get();
                        format!("{}", track_meta)
                    } else {
                        String::new()
                    })
                    .wrap(Wrap { trim: false })
                    .block(Block::default().title("Track Info").borders(Borders::ALL)),
                    art_info_split[1],
                );
            })
            .unwrap();
    }

    pub async fn play(&mut self) {
        self.lists.left_clear_filter();
        self.lists.right_clear_filter();
        self.bottom_bar = BottomBar::Playback;

        let pos = self.lists.right_index_raw().unwrap_or_else(|| if self.shuffle {
            let mut rng = UnwrapErr(&mut SysRng);
            rng.random_range(0..self.lists.right_items_len())
        } else {
            0
        });

        let tracks = self
            .lists
            .tracks
            .items();

        let files = tracks[pos..]
            .iter()
            .chain(tracks[..pos].iter())
            .map(|e| e.0.get().path.display().to_string());

        self.play_files(files).await;

    }

    async fn play_files(&self, files: impl Iterator<Item = String>) {
        self.mpv
            .command(vec![json!("playlist_clear")])
            .await
            .unwrap()
            .unwrap();
        for file in files.enumerate().map(|(idx, f)| {
            [json!("loadfile"), json!(f), {
                if idx == 0 {
                    json!("replace")
                } else {
                    json!("append")
                }
            }]
        }) {
            self.mpv.command(file.to_vec()).await.unwrap().unwrap();
        }

        if self.shuffle {
            self.mpv
                .command(vec![json!("playlist-shuffle")])
                .await
                .unwrap()
                .unwrap();
        }
    }
}

fn main() -> color_eyre::Result<()> {
    let db = SongsDb::open().unwrap();
    let args = Args::parse();

    match args.command {
        Some(Subcommands::Metadata { file }) => {
            dbg!(db.get_file_metadata(&file)?.as_ref().map(|f| f.get()));
            Ok(())
        }
        Some(Subcommands::Albums) => {
            let mut stdout = BufWriter::new(stdout().lock());

            db.albums().unwrap().try_for_each(|a| {
                let DbKey::AlbumEntry { name, .. } = a.as_ref().unwrap().db_prefix() else {
                    return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "Didn't get an album from that album"));
                };
                stdout.write_all(name.as_bytes())?;
                stdout.write_all(b"\n")
            }).map_err(|e| e.into())
        }
        Some(Subcommands::Scan { dir }) => {
            db.scan(dir).unwrap();
            Ok(())
        }
        _ => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let mut event_stream = EventStream::new();
                let mut app = App::new(db).await?;

                let size = terminal::size().unwrap();
                app.handle_input(event::Event::Resize(size.0, size.1)).await;

                let mut file_path= Arc::new(String::new());


                loop {
                    app.draw();

                   
                    tokio::select! {
                        _ = app.mpv.notify.notified() => {
                            let path = app.mpv.path();
                            if !Arc::ptr_eq(&path, &file_path) && !path.is_empty() {
                                if let Ok(info) = app.db.get_file_metadata(Path::new(path.as_str())) {
                                    app.current_track_info = info;
                                } else {
                                    app.current_track_info = None;
                                }
                                file_path = path;
                            }
                        },
                        e = event_stream.next() => if app.handle_input(e.unwrap().unwrap()).await { break }
                    }
                }

                ratatui::restore();
                Ok(())
            }),
    }
}
