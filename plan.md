# AGENTS
- do NOT modify this file

# expected features
- hierarchical style with following entities and their level
    - Overdue
        - due by date then time (if available)
        - tasks and events only
        - not any entity is allowed to be created under `Overdue` section
        - sorted by date then alphabet

    - Ongoing
        - like `Overdue` but tasks marked as: 
            - ongoing via `/ongoing` 

    - Today 
        - tasks/events due today

    - events
        - metadata
            - name
            - time from start to end
            - estimated time to complete
            - related docs/notes

    - projects, events
        - tasks (can be nested to create subtasks)
            - metadata as a markdown file in a right-sided panel
                - name
                - due date + estimated remaining time
                - estimated time to complete
                - docs

- nesting behavior
    - effective
        - projects
        - tasks

    - inline suggestion
        - pop-up window
            - minimalism
            - matches only
            - Tab/Shift-Tab: moving backward/forward

        - show only the matching name (no placeholders)

        - expected behavior
            - /project abc
                - popup will show matches while typing (not display all levels, only 1, like abcdel/)
                - `Enter` means to use the selection

- metadata as a editable markdown file in a right-sided panel
    - Vim is the main editor
    - the panel is hidden until the /details cmd is entered

- /command follows the CRUD operations
    - create
        - /project
        - /event
        - /task
            - effective for projects, events, tasks and Today (currently selected or under)
    - read
        - /details
            - read-only mode
    - delete
        - /done
            - mark an entity as done
        - /del
            - effective for any currently selected entity
    - update
        - /edit
            - effective for any currently selected entity

- storage
    - local
        - detect $XDG_DATA_HOME/copitask/ folder
            - create one if not detected
    - cloud
        - sign-in to Google Drive via web browser when entering `copitask login` from terminal
        - local storage as fallback

- app update
    - via `copitask update`
    - via `pop-up notification`
    - triggered by the `main` branch in remote repo

- fuzzy search
    - triggered by `ff` in Normal mode
    - input
        - use existing command input component
    - output
        - live-updated results inside a separate component right above the input component
        - use Tab/Shift-Tab for moving forward/backward
    - the background is dimmed to focus on the floating component

# expected UI/UX
- Vim style
    - Normal mode
        - browsing with j/k movement
        - relative line number with <number>j/k movement
            - the current line number should be highlighted, left-indented (not in the same line number column of the other lines)
    - Command mode
        - bottom input box
    - Search mode
        - inline and global search
            - right panel only
    - Visual mode
        - select
            - triggered by v
        - block
            - triggered by Ctrl-Q
        - effective when in editing mode

- `Overdue` section for undone tasks
    - placed above `Today`
    - separate section where no projects, events or tasks can be created

- icons for entities
    - Ovedue: 󰥕
    - Ongoing: 
    - Today: 󰃶
    - events section: 
    - project
        - open: 
        - close: 
        - empty (without any tasks): 
    - task
        - undone: 󰄰
        - done: 󱤧
    
    - `projects` and `events` section: /

- summarization
    - `Overdue` and `Today`:  (󰘻 : <count>, 󰠠 : <count>)
        - if count is 0, do not show

    - `projects` and `events`: (󰚒 : <count>)
        - if count is 0, do not show
        - append  to tasks/events with missing due/start date
        - place alphabetically sorted tasks/events with missing due/start date at top of `projects` and `events` sections
            - foreground color matches with one used for `Overdue`
            - put them at root level of `projects` section, outside their parent project/event (like a symlink)

- when opening copitask, do NOT drop down any sections

# expected AI integration

# expected techstack
- TUI
    - Ratatui
