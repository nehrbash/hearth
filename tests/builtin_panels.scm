;; Every built-in panel loads, draws, and still draws once each of its workers is gone.
(use-modules (desktop-services) (ui) (json) (srfi srfi-1))
(define (check value message) (unless value (error message)))

(for-each
  (lambda (name)
    (let* ((service (make-desktop-service name "/nonexistent"))
           (model (desktop-service-model service))
           (draws!
            (lambda (state)
              (let* ((nodes (vector->list ((desktop-service-nodes service) model)))
                     (keys (map (lambda (node) (ui-field node "key")) nodes)))
                (check (pair? nodes) (string-append name " is empty " state))
                (check (= (length keys) (length (delete-duplicates keys)))
                       (string-append name " repeats a node key " state))
                (scm->json-string (list->vector nodes))
                (scm->json-string ((desktop-service-data service) model))))))
      (draws! "at start")
      (for-each (lambda (worker)
                  ((desktop-service-message! service) model (assq-ref worker 'name)
                   '(("type" . "unavailable") ("error" . "Worker stopped")) (lambda _ #t)))
                (remove (lambda (worker) (assq-ref worker 'oneshot)) (desktop-service-workers service)))
      (draws! "without its workers")))
  '("capture" "display" "network" "audio" "bluetooth" "tray" "notifications" "media" "dashboard"
    "cheatsheet" "reminders" "session" "share" "wallpaper" "tailscale" "syncthing" "guix"))
(display "built-in panel tests passed\n")
