# AGENTS
- do NOT modify this file
- propse plan and wait for explicit approval
- export changes to `implementation.md`

# expected features
- hierarchical entities
    - Overdue: 
        - desc:
            - overdue 
            - sorted 
                - date
                - time (if available)
                - alphabet (same due)
        - entities: 
            - `task` 
                - $EDITOR=vim
                    - spawned inside `right panel`
                - metadata
                    - name
                    - due
                        - use current date if no date is specified
                    - estimated time to complete
                    - docs 
                - notes
            - `event` 
                - $EDITOR=vim
                    - spawned inside `right panel`
                - metadata
                    - name
                    - start/end
                    - estimated time to complete
                    - docs 
                    - notes
        -  commands
            - `/done`
            - `/ongoing`   
            - `/del`

    - Ongoing: like `Overdue`
        - commands
            - `/ongoing` (toggle)
        - prepend entities with count-down clock

    - Today 
        - due `task`(s) and `event`(s) only

    - events: 
        - des:
            - independent events (not nested by any `project`)
        - entities:
            - `event`
                - `task`

    - projects: 
        - entities:
            - `project`
                - `event`
                - `task`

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

- /command follows the CRUD operations
    - Create
        - /project
        - /event
        - /task
            - effective for:
                - `project`
                - `event`
                - `task`
                    - create nested `task`
    - Read
        - /details
            - read-only mode
    - Update
        - /ongoing
            - effective for:
                - `task` (manually)
                - `event` (automatically)
        - /edit
            - effective for: 
                - `task`
                - `event`
            - open $EDITOR
    - Delete
        - /done
            - effective for:
                - `task`
        - /del
            - effective for:
                - `task`
                - `event`
                - `project`

- storage
    - local
        - detect $XDG_DATA_HOME/copitask/ folder
            - create one if not detected
        - fallback for `remote`
        - state:
            - Local
    - remote
        - Google Drive sign-in via web browser 
        - commands: `copitask login`
        - states: 
            - GDrive
            - Syncing
        - auto-sync
            - triggered by CRUD operations
        - background-sync
            - triggered when app is exited

- app update
    - via:
        - `copitask update` (manually)
        - pop-up notification (auto)
    - track the remote `main` branch

# expected UI/UX
- layout
    - left panel
        - browser
    - right panel
        - editor
        - display info
    - bottom box
        - user's input

- modes: Vim style
    - Normal mode
        - effective for both panels
        - <number>j/k movement
            - relative line number
                - highlighted current line with left-indented number
        - fuzzy finding
            - triggered by `ff`
            - live-updated results while typing in `bottom box`
            - dimmed background
        - copy 
        - paste
            - task
                - event, project: nested task
                - task: prompt user to choose between create same-level or nested task
        - delete
    - Command mode
        - triggered by only `/`
        - bottom box
    
    - Visual mode
        - copy 
        - paste
            - task
                - event, project: nested task
                - task: prompt user to choose between create same-level or nested task
        - delete

- icons:
    - Ovedue: 󰥕
    - Ongoing: 
    - Today: 󰃶
    - event
        - without task: ⚡︎
        - with task: 
        - ongoing: 
            - with task: 
            - without task:  
    - project
        - open: 
        - close: 
        - empty (no or all-completed tasks/events): 
    - task
        - undone: 󰄰
            - replacable by other icons
        - done: 󱤧
        - ongoing: 
            - with task: 
            - without task:  
        - overdue: 󰥕 
        - nesting task: 󰘼
    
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

# expected techstack
- TUI
    - Ratatui
