(define-module (capture-ui)
  #:use-module (ui)
  #:use-module (theme)
  #:use-module (controls)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-9)
  #:use-module (srfi srfi-13)
  #:export (make-capture-ui capture-ui-update! capture-ui-disconnected!
            capture-ui-nodes capture-ui-data capture-ui-activate! capture-ui-input!
            capture-ui-status capture-ui-pending?))

(define (field object key) (and (list? object) (ui-field object key)))
(define (items object key)
  (let ((value (field object key))) (if (vector? value) (vector->list value) '())))
(define (bounded-text value limit)
  (and (string? value) (<= (string-length value) limit)
       (not (string-index value #\nul))))

(define-record-type <capture-ui>
  (%make-ui snapshot pending serial status confirm)
  capture-ui?
  (snapshot snapshot set-snapshot!) (pending pending set-pending!)
  (serial serial set-serial!) (status capture-ui-status set-status!)
  (confirm confirm set-confirm!))

(define (capture-ui-pending? model) (pending model))

(define (make-capture-ui)
  (%make-ui #f #f 0 "Waiting for screenshot service" #f))

(define (capture-ui-data _model)
  '((sensitive . #t) (surface . "desktop-capture") (image_history . #t)))

(define (capture-ui-disconnected! model)
  (set-snapshot! model #f)
  (set-pending! model #f)
  (set-confirm! model #f)
  (set-status! model "Capture service unavailable"))

(define (capture-ui-update! model message)
  (cond
    ((equal? (field message "service") "capture")
     (if (equal? (field message "status") "available")
         (let ((state (field message "state")))
           (unless (and (vector? (field state "items"))
                        (boolean? (field state "truncated"))
                        (<= (vector-length (field state "items")) 200))
             (error "Invalid capture history"))
           (for-each
             (lambda (item)
               (unless (and (bounded-text (field item "id") 128)
                            (bounded-text (field item "name") 255)
                            (boolean? (field item "saved"))
                            (integer? (field item "bytes"))
                            (<= 0 (field item "bytes") (* 128 1024 1024)))
                 (error "Invalid screenshot history item")))
             (items state "items"))
           (set-snapshot! model state)
           (when (equal? (capture-ui-status model) "Waiting for screenshot service")
             (set-status! model "Screenshot history")))
         (capture-ui-disconnected! model)))
    ((and (equal? (field message "type") "result")
          (pending model)
          (equal? (field message "request_id") (pending model)))
     (unless (equal? (field message "status") "started")
       (set-pending! model #f)
       (set-confirm! model #f)
       (let ((detail (field message "message")))
         (set-status! model
           (if (bounded-text detail 256)
               detail
               (cond ((equal? (field message "status") "captured") "Screenshot captured and copied")
                     ((equal? (field message "status") "color_picked")
                      (string-append "Copied color " (or (field message "color") "")))
                     ((equal? (field message "status") "copied") "Screenshot copied")
                     ((equal? (field message "status") "saved") "Screenshot saved")
                     ((equal? (field message "status") "deleted") "Screenshot deleted")
                     ((equal? (field message "status") "cancelled") "Capture cancelled")
                     ((equal? (field message "status") "failed") "Capture failed")
                     (else "Capture action finished")))))))
    (else #f)))

(define (send-action! model action send)
  (unless (pending model)
    (set-serial! model (+ 1 (serial model)))
    (let ((id (format #f "capture-~a" (serial model))))
      (set-pending! model id)
      (set-status! model (cond ((string-prefix? "capture_" action) "Hiding panel before capture…")
                               ((equal? action "pick_color") "Choose a pixel…")
                               (else "Working…")))
      (send `((type . "action") (request_id . ,id) (action . ,action))))))

(define (item-id key prefix)
  (and (string? key) (string-prefix? prefix key) (substring key (string-length prefix))))

(define (find-item model id)
  (find (lambda (item) (equal? (field item "id") id))
        (items (snapshot model) "items")))

(define (request-delete! model send)
  (let* ((target (confirm model))
         (item (and target (find-item model (field target "id")))))
    (if item
        (begin
          (set-serial! model (+ 1 (serial model)))
          (let ((request-id (format #f "capture-~a" (serial model))))
            (set-pending! model request-id)
            (set-confirm! model #f)
            (set-status! model "Deleting screenshot…")
            (send `((type . "action") (request_id . ,request-id) (action . "delete")
                    (item_id . ,(field target "id"))))))
        (begin
          (set-confirm! model #f)
          (set-status! model "Screenshot history changed; choose again")))))

(define (capture-ui-activate! model key send)
  (cond
    ((pending model) #f)
    ((confirm model)
     (cond ((equal? key "cancel-delete") (set-confirm! model #f))
           ((equal? key "confirm-delete") (request-delete! model send))
           (else #f)))
    (else
  (cond
    ((equal? key "capture-full") (send-action! model "capture_full" send))
    ((equal? key "capture-region") (send-action! model "capture_region" send))
    ((equal? key "pick-color") (send-action! model "pick_color" send))
    ((equal? key "refresh") (set-status! model "History refreshes after each capture action"))
    ((item-id key "copy-")
     => (lambda (id) (send-action! model "copy_image" (lambda (request) (send (acons 'item_id id request))))))
    ((item-id key "save-")
     => (lambda (id) (send-action! model "save" (lambda (request) (send (acons 'item_id id request))))))
    ((item-id key "delete-")
     => (lambda (id)
          (let ((item (find-item model id)))
            (when item
              (set-confirm! model `((id . ,id) (name . ,(field item "name"))))))))
    (else #f)))))

(define (capture-ui-input! model message send)
  (if (equal? (field message "event") "activate")
      (capture-ui-activate! model (field message "key") send)
      #f))

(define (color-value value)
  (and (string? value) (= (string-length value) 7) (char=? (string-ref value 0) #\#)
       (catch #t
         (lambda ()
           (vector (string->number (substring value 1 3) 16)
                   (string->number (substring value 3 5) 16)
                   (string->number (substring value 5 7) 16) 255))
         (lambda _ #f))))

(define (capture-ui-nodes model)
  (let* ((width 720) (height 760) (snapshot (snapshot model))
         (history (items snapshot "items"))
         (visible (take history (min 8 (length history))))
         (confirm-id (confirm model)) (nodes '()))
    (define (add value) (set! nodes (cons value nodes)))
    (define (rect key x y w h color)
      (add `((key . ,key) (kind . "rect") (bounds . ,(vector x y w h)) (color . ,color))))
    (define (text key x y w h value size color)
      (add `((key . ,key) (kind . "text") (bounds . ,(vector x y w h))
             (text . ,value) (font_size . ,size) (color . ,color))))
    (define (button key title x y w)
      (for-each add
        (scene-button-nodes
          key x y w 34 title
          (if confirm-id
              (and (member key '("confirm-delete" "cancel-delete")) (not (pending model)))
              (not (pending model)))
          'surface-raised #:text-size 13 #:text-suffix "-label"
          #:text-top 5 #:text-height 24)))
    (rect "capture-background" 0 0 width height (theme-color 'scrim))
    (rect "capture-panel" 20 20 680 720 (theme-color 'surface))
    (text "capture-title" 44 34 500 38 "Screenshots and color" 26 (theme-color 'text))
    (text "capture-status" 44 72 632 24 (capture-ui-status model) 14 (theme-color 'text-muted))
    (button "capture-full" "Full screen" 44 112 146)
    (button "capture-region" "Select region" 198 112 146)
    (button "pick-color" "Pick color" 352 112 146)
    (let ((last-color (color-value (field snapshot "last_color"))))
      (when last-color (rect "capture-last-color" 510 116 28 26 last-color))
      (text "capture-last-color-label" 546 116 130 26 (or (field snapshot "last_color") "No color yet") 13 (theme-color 'text-muted)))
    (text "capture-history-label" 44 164 632 26
          (format #f "Recent screenshots · ~a~a" (length history)
                  (if (field snapshot "truncated") "+" "")) 17 (theme-color 'text))
    (if (null? visible)
        (text "capture-empty" 44 204 632 45 "No screenshots captured" 16 (theme-color 'text-muted))
        (for-each
          (lambda (item index)
            (let* ((id (field item "id")) (y (+ 202 (* index 58)))
                   (saved? (field item "saved")))
              (text (string-append "capture-item-" id) 44 y 344 24
                    (string-append (field item "name") (if saved? " · saved" "")) 14 (theme-color 'text))
              (text (string-append "capture-size-" id) 44 (+ y 24) 344 18
                    (format #f "~a KiB" (quotient (+ (field item "bytes") 1023) 1024)) 12 (theme-color 'text-muted))
              (button (string-append "copy-" id) "Copy" 402 y 72)
              (unless saved? (button (string-append "save-" id) "Save" 480 y 72))
              (button (string-append "delete-" id) "Delete" 558 y 72)))
          visible (iota (length visible))))
    (when confirm-id
      (add `((key . "capture-confirm-scrim") (kind . "rect") (bounds . ,(vector 0 0 width height))
             (input . #t) (color . ,(theme-color 'scrim))))
      (rect "capture-confirm-panel" 160 300 400 160 (theme-color 'surface-raised))
      (text "capture-confirm-title" 184 320 352 32
            (string-append "Delete " (field confirm-id "name") "?") 19 (theme-color 'text))
      (button "confirm-delete" "Delete" 184 382 128)
      (button "cancel-delete" "Cancel" 328 382 128))
    (list->vector (reverse nodes))))
