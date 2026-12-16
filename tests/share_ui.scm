(use-modules (share-ui) (desktop-services) (ice-9 textual-ports) (srfi srfi-1) (srfi srfi-13))
(define (check value message) (unless value (error message)))
(define (keys nodes) (map (lambda (node) (assq-ref node 'key)) (vector->list nodes)))

(define windows
  (parse-window-list
   "11[HC>]firefox[HT>]Docs — Firefox[HE>]9001[HA>]12[HC>]foot[HT>]shell[HE>]0[HA>]x1[HC>]bad[HT>]handle[HE>]0[HA>]13[HC>]broken[HA>]"))
(check (equal? windows '(("11" "firefox" "Docs — Firefox") ("12" "foot" "shell")))
       "window list parsing")
(check (null? (parse-window-list #f)) "missing window list")
(check (equal? (parse-screen-list "DP-1\nHDMI-A-1\nbad name\n") '("DP-1" "HDMI-A-1"))
       "screen list parsing")

(define (fresh) (make-share-ui windows '("DP-1" "HDMI-A-1")))

(let ((model (fresh)))
  (check (not (share-closed? model)) "opens unanswered")
  (check (member "share-window-1" (keys (share-nodes model))) "window rows")
  (check (member "share-screen-1" (keys (share-nodes model))) "screen buttons")
  (check (not (share-activate! model "share-window-7")) "out-of-range window")
  (check (share-activate! model "share-window-1") "window choice")
  (check (equal? (share-reply model) "window:12") "window reply")
  (check (share-closed? model) "closes on choice")
  (check (not (share-activate! model "share-screen-0")) "first answer wins"))

(let ((model (fresh)))
  (share-activate! model "share-screen-1")
  (check (equal? (share-reply model) "screen:HDMI-A-1") "screen reply"))

(let ((model (fresh)))
  (share-input! model '((event . "keypress") (name . "Escape")))
  (check (equal? (share-reply model) "") "escape cancels"))

(let ((model (fresh)) (path (string-append (or (getenv "TMPDIR") "/tmp") "/hearth-share-reply-test")))
  (share-activate! model "share-region")
  (share-write-reply! model path)
  (check (equal? (call-with-input-file path get-string-all) "region")
         "reply file")
  (delete-file path))

(let ((many (map (lambda (i) (list (number->string i) "app" "title")) (iota 20))))
  (check (= share-max-windows (length (share-ui-windows (make-share-ui many '()))))
         "window rows are capped"))

(setenv "XDPH_WINDOW_SHARING_LIST" "5[HC>]app[HT>]title[HE>]0[HA>]")
(setenv "HEARTH_SHARE_SCREENS" "DP-1")
(unsetenv "HEARTH_SHARE_REPLY")
(let ((service (make-desktop-service "share" "/nonexistent")))
  (check (null? (desktop-service-workers service)) "share panel needs no worker")
  (check ((desktop-service-activate! service) (desktop-service-model service) "share-window-0" #f)
         "share service activation")
  (check (equal? (share-reply (desktop-service-model service)) "window:5") "service reply"))
(display "Share UI tests passed\n")
