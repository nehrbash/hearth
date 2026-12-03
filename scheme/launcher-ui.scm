(define-module (launcher-ui)
  #:use-module (ice-9 match)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-9)
  #:use-module (srfi srfi-13)
  #:use-module (text-editor)
  #:use-module (theme)
  #:export (make-launcher-ui launcher-mode launcher-query launcher-results launcher-windows
            launcher-selected launcher-status launcher-request! launcher-message! launcher-input!
            launcher-tick! launcher-nodes launcher-data launcher-viewport! launcher-closed?
            launcher-backend-unavailable!))

(define (field value key)
  (and (list? value) (or (assoc-ref value key) (assq-ref value (string->symbol key)))))
(define (value value key default)
  (let ((result (field value key))) (if (or (not result) (eq? result 'null)) default result)))
(define (now-ms)
  (quotient (* 1000 (get-internal-real-time)) internal-time-units-per-second))

(define-record-type <launcher-ui>
  (%make-launcher mode editor results windows truncated request-id request-kind request-query serial
                  selected status error deadline width height closed)
  launcher-ui?
  (mode launcher-mode set-mode!) (editor editor)
  (results launcher-results set-results!) (windows launcher-windows set-windows!)
  (truncated truncated? set-truncated!) (request-id request-id set-request-id!)
  (request-kind request-kind set-request-kind!) (request-query request-query set-request-query!)
  (serial serial set-serial!) (selected launcher-selected set-selected!)
  (status launcher-status set-status!) (error error set-error!) (deadline deadline set-deadline!)
  (width width set-width!) (height height set-height!) (closed closed? set-closed!))

(define* (make-launcher-ui #:optional (mode "apps"))
  (%make-launcher mode (make-text-editor) '() '() #f #f #f #f 0 0
                  "Loading applications…" #f #f 720 760 #f))
(define (launcher-query model) (editor-text (editor model)))
(define (launcher-closed? model) (closed? model))
(define (launcher-backend-unavailable! model)
  (set-request-id! model #f)
  (set-request-kind! model #f)
  (set-results! model '())
  (set-windows! model '())
  (set-deadline! model #f)
  (set-status! model "Desktop backend unavailable")
  (set-error! model #t))
(define (launcher-data _model) '((sensitive . #t) (surface . "desktop-launcher")))

(define (next-id! model)
  (set-serial! model (+ 1 (serial model)))
  (number->string (serial model)))

(define (send-request! model send kind request)
  (let ((id (next-id! model)))
    (set-request-id! model id)
    (set-request-kind! model kind)
    (set-request-query! model (and (equal? kind "search_apps") (launcher-query model)))
    (set-status! model (cond ((equal? kind "search_apps") "Searching…")
                             ((equal? kind "list_windows") "Loading windows…")
                             ((equal? kind "launch_app") "Opening application…")
                             (else "Switching window…")))
    (set-error! model #f)
    (send (append `((request_id . ,id) (type . ,kind)) request))))

(define (launcher-request! model send)
  (unless (request-id model)
    (if (equal? (launcher-mode model) "apps")
        (send-request! model send "search_apps" `((query . ,(launcher-query model))))
        (send-request! model send "list_windows" '()))))

(define (result-list result key)
  (let ((items (field result key)))
    (if (vector? items) (vector->list items) '())))

(define (launcher-message! model message send)
  (when (equal? (field message "request_id") (request-id model))
    (let ((kind (request-kind model)) (request-query (request-query model)))
      (set-request-id! model #f)
      (set-request-kind! model #f)
      (if (not (field message "ok"))
          (begin (set-status! model (value message "error" "Desktop request failed"))
                 (set-error! model #t))
          (let ((result (field message "result")))
            (cond
              ((equal? kind "search_apps")
               (if (or (not (equal? request-query (launcher-query model)))
                       (not (equal? (launcher-mode model) "apps")))
                   (set-deadline! model (now-ms))
                   (begin
                     (set-results! model (result-list result "apps"))
                     (set-truncated! model (field result "truncated"))
                     (set-selected! model 0)
                     (set-status! model (format #f "~a application~a~a"
                                                (length (launcher-results model))
                                                (if (= (length (launcher-results model)) 1) "" "s")
                                                (if (truncated? model) " · more results omitted" ""))))))
              ((equal? kind "list_windows")
               (if (not (equal? (launcher-mode model) "windows"))
                   (set-deadline! model (now-ms))
                   (begin
                     (set-windows! model (result-list result "windows"))
                     (set-truncated! model (field result "truncated"))
                     (set-selected! model
                       (or (list-index (lambda (window) (field window "focused")) (launcher-windows model)) 0))
                     (set-status! model (format #f "~a window~a~a"
                                                (length (launcher-windows model))
                                                (if (= (length (launcher-windows model)) 1) "" "s")
                                                (if (truncated? model) " · some windows omitted" ""))))))
              ((or (equal? kind "launch_app") (equal? kind "focus_window"))
               (set-status! model (if (equal? kind "launch_app") "Application opened" "Window focused"))
               (set-closed! model #t))))))))

(define (request-selection! model send)
  (let* ((items (if (equal? (launcher-mode model) "apps")
                    (launcher-results model) (launcher-windows model)))
         (item (and (pair? items) (list-ref items (modulo (launcher-selected model) (length items))))))
    (when item
      (if (equal? (launcher-mode model) "apps")
          (send-request! model send "launch_app"
                         `((id . ,(field item "id")) (token . ,(field item "token"))))
          (send-request! model send "focus_window"
                         `((instance . ,(field item "instance")) (address . ,(field item "address"))
                           (pid . ,(field item "pid"))))))))

(define (select-mode! model mode send)
  (unless (equal? mode (launcher-mode model))
    (set-mode! model mode)
    (set-selected! model 0)
    (set-error! model #f)
    (set-deadline! model #f)
    (when (not (request-id model)) (launcher-request! model send))))

(define (move-selection! model delta)
  (let ((count (length (if (equal? (launcher-mode model) "apps")
                           (launcher-results model) (launcher-windows model)))))
    (when (> count 0)
      (set-selected! model (modulo (+ (launcher-selected model) delta count) count)))))

(define (launcher-input! model message send)
  (let ((event (field message "event")))
    (cond
      ((equal? event "text")
       (when (and (equal? (launcher-mode model) "apps")
                  (editor-input! (editor model) (value message "text" "") 4096))
         (set-deadline! model (+ (now-ms) 120))
         (set-status! model "Waiting to search…")
         (set-error! model #f)))
      ((equal? event "keypress")
       (let ((name (field message "name")))
         (cond
           ((member name '("Up" "ArrowUp")) (move-selection! model -1))
           ((member name '("Down" "ArrowDown")) (move-selection! model 1))
           ((equal? name "Return") (request-selection! model send))
           ((and (equal? (launcher-mode model) "apps") (editor-key! (editor model) message))
            (set-deadline! model (+ (now-ms) 120))
             (set-status! model "Waiting to search…")))))
      ((equal? event "activate")
       (let ((key (field message "key")))
         (cond
           ((equal? key "mode-apps") (select-mode! model "apps" send))
           ((equal? key "mode-windows") (select-mode! model "windows" send))
           ((and (string? key) (string-prefix? "app-" key))
            (set-selected! model (string->number (substring key 4)))
            (request-selection! model send))
           ((and (string? key) (string-prefix? "window-" key))
            (set-selected! model (string->number (substring key 7)))
            (request-selection! model send))))))))

(define* (launcher-tick! model send #:optional (timestamp (now-ms)))
  (when (and (deadline model) (>= timestamp (deadline model)))
    (set-deadline! model #f)
    (when (not (request-id model))
      (if (equal? (launcher-mode model) "apps")
          (send-request! model send "search_apps" `((query . ,(launcher-query model))))
          (send-request! model send "list_windows" '()))
      #t)))

(define (launcher-viewport! model message)
  (let ((w (field message "width")) (h (field message "height")))
    (when (and (number? w) (number? h) (> w 0) (> h 0))
      (set-width! model w) (set-height! model h))))

(define (search-display model)
  (let* ((editor (editor model)) (text (launcher-query model))
         (selection (editor-selection editor)) (cursor (editor-cursor editor)))
    (if selection
        (string-append (substring text 0 (car selection)) "["
                       (substring text (car selection) (cdr selection)) "]"
                       (substring text (cdr selection)))
        (string-append (substring text 0 cursor) "│" (substring text cursor)))))

(define (launcher-nodes model)
  (let* ((vw (width model)) (vh (height model))
         (pw (max 1 (min 680 (- vw 32))))
         (ph (max 1 (min 620 (- vh 32))))
         (x (/ (- vw pw) 2)) (y (/ (- vh ph) 2))
         (items (if (equal? (launcher-mode model) "apps")
                    (launcher-results model) (launcher-windows model)))
         (row-height 54) (list-top (+ y 204))
         (visible-count (max 0 (min 7 (inexact->exact (floor (/ (- (+ y ph) list-top 24) row-height))))))
         (start (if (zero? visible-count) 0
                    (min (max 0 (- (launcher-selected model) visible-count -1))
                         (max 0 (- (length items) visible-count)))))
         (visible (take (drop items start) (min visible-count (- (length items) start))))
         (panel (theme-color 'surface))
         (raised (theme-color 'surface-raised))
         (accent (theme-color 'accent))
         (text-color (theme-color 'text))
         (muted (theme-color 'text-muted))
         (nodes '()))
    (define (add node) (set! nodes (cons node nodes)))
    (define (rect key bx by bw bh color . flags)
      (add (append `((key . ,key) (kind . "rect") (bounds . ,(vector bx by bw bh)) (color . ,color)) flags)))
    (define (label key bx by bw bh value size color . flags)
      (add (append `((key . ,key) (kind . "text") (bounds . ,(vector bx by bw bh))
                     (text . ,value) (font_size . ,size) (color . ,color)) flags)))
    (define (button key bx by bw bh fill)
      (rect key bx by bw bh fill '(input . #t)))
    (rect "scrim" 0 0 vw vh (theme-color 'scrim))
    (rect "panel" x y pw ph panel)
    (rect "panel-cap" x y pw 5 (theme-color 'primary))
    (label "title" (+ x 24) (+ y 20) (- pw 48) 36 "Find apps and windows" 28 text-color)
    (button "mode-apps" (+ x 24) (+ y 70) 132 36
            (if (equal? (launcher-mode model) "apps") (theme-color 'primary-soft) raised))
    (label "mode-apps-label" (+ x 36) (+ y 76) 112 26 "Applications" 14 text-color)
    (button "mode-windows" (+ x 164) (+ y 70) 132 36
            (if (equal? (launcher-mode model) "windows") (theme-color 'primary-soft) raised))
    (label "mode-windows-label" (+ x 176) (+ y 76) 112 26 "Windows" 14 text-color)
    (when (equal? (launcher-mode model) "apps")
      (rect "search-box" (+ x 24) (+ y 122) (- pw 48) 42 raised '(input . #t) '(autofocus . #t))
      (label "search-text" (+ x 36) (+ y 130) (- pw 72) 28
             (if (string-null? (launcher-query model)) "│ Search applications…"
                 (search-display model)) 16
             (if (string-null? (launcher-query model)) muted text-color)))
    (label "status" (+ x 24) (+ y 174) (- pw 48) 26 (launcher-status model) 13
           (if (error model) accent muted))
    (cond
      ((and (null? items) (not (request-id model)))
       (label "empty" (+ x 24) (+ y 225) (- pw 48) 48
              (if (equal? (launcher-mode model) "apps") "No matching applications" "No open windows") 18 muted))
      ((null? items)
       (label "loading" (+ x 24) (+ y 225) (- pw 48) 48 "Waiting for desktop…" 18 muted))
      (else
       (for-each
         (lambda (item index)
           (let* ((row-y (+ list-top (* row-height index)))
                  (key (format #f "~a-~a" (if (equal? (launcher-mode model) "apps") "app" "window") index))
                  (selected? (= index (launcher-selected model)))
                  (primary (if (equal? (launcher-mode model) "apps") (field item "name") (field item "title")))
                  (secondary (if (equal? (launcher-mode model) "apps")
                                 (or (field item "generic_name") (field item "comment") (field item "id"))
                                 (format #f "~a · ~a" (value item "class" "Unknown app")
                                         (value item "workspace" "Unknown workspace")))))
             (button key (+ x 24) row-y (- pw 48) 48 (if selected? (theme-color 'primary-soft) raised))
             (label (string-append key "-name") (+ x 36) (+ row-y 5) (- pw 72) 21
                    (if (string? primary) primary "Untitled") 15 text-color)
             (label (string-append key "-detail") (+ x 36) (+ row-y 26) (- pw 72) 18
                    (if (string? secondary) secondary "") 12 muted)))
         visible (iota (length visible) start))))
    (label "footer" (+ x 24) (- (+ y ph) 32) (- pw 48) 22
           (if (equal? (launcher-mode model) "apps") "↑ ↓ select · Enter open · Esc close"
               "↑ ↓ select · Enter focus · Esc close") 12 muted)
    (list->vector (reverse nodes))))
