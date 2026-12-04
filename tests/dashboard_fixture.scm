(use-modules (dashboard-ui)
             (dashboard-fixtures)
             (json)
             (srfi srfi-1)
             (srfi srfi-13)
             (ui))

(define (wall-ms)
  (let ((now (gettimeofday))) (+ (* 1000 (car now)) (quotient (cdr now) 1000))))

(define (seed! model timestamp)
  (dashboard-tick! model timestamp)
  (for-each
    (lambda (entry)
      (dashboard-message! model (car entry) (wire ((cdr entry) timestamp))))
    (list (cons "upower" upower)
          (cons "mpris" mpris)
          (cons "hyprland" hyprland))))

(define (write-nodes path model)
  (call-with-output-file path
    (lambda (port) (display (scm->json-string (dashboard-nodes model)) port))))

(define output-dir (or (and (pair? (cdr (command-line))) (cadr (command-line))) "artifacts"))
(unless (file-exists? output-dir) (mkdir output-dir))
(define timestamp (wall-ms))
(define workspace-model (make-dashboard-ui))
(seed! workspace-model timestamp)
(write-nodes (string-append output-dir "/dashboard-workspaces.nodes.json") workspace-model)

(define tasks-model (make-dashboard-ui))
(seed! tasks-model timestamp)
(dashboard-message! tasks-model "tasks"
                    (wire (tasks timestamp (- (/ timestamp 1000.0) 60))))
(define tasks-tab
  (find (lambda (key) (string-suffix? "tab-tasks" key))
        (map (lambda (node) (ui-field node "key"))
             (vector->list (dashboard-nodes tasks-model)))))
(unless (and tasks-tab (dashboard-activate! tasks-model tasks-tab))
  (error "Dashboard tasks tab is missing"))
(write-nodes (string-append output-dir "/dashboard-tasks.nodes.json") tasks-model)
