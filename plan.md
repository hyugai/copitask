# AGENTS
- do NOT modify this file

# expected features
- hierarchical style with following entities and their level
    - todays 
        - tasks/events due today
    - events
        - metadata
            - name
            - time from start to end
            - estimated time to complete
            - related docs/notes
    - projects, events
        - tasks (can be nested to create subtasks)
            - metadata as as markdown file in a right-sided panel
                - name
                - due date + estimated remaining time
                - estimated time to complete
                - docs

- metadata as a editable markdown file in a right-sided panel
    - Vim is the main editor
    - the panel is hidden until the /details cmd is entered

- /command follows the CRUD operations
    - create
        - /project
        - /event
        - /task
            - effective for projects (currently selected or under)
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

# expected UI/UX
- Vim style
    - Normal mode
        - browsing with j/k movement
    - Command mode
        - bottom input box

# expected AI integration

# expected techstack
- TUI
    - Ratatui
