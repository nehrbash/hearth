(define-module (share-ui)
  #:use-module (ui)
  #:use-module (controls)
  #:use-module (theme)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-9)
  #:use-module (srfi srfi-13)
  #:export (parse-window-list parse-screen-list make-share-ui share-ui-windows
            share-ui-screens share-reply share-closed? share-activate! share-input!
            share-nodes share-data share-write-reply! share-max-windows))

(define share-max-windows 8)
(define share-max-screens 3)

(define (field value key)
  (and (list? value) (ui-field value key)))

(define (split-on text separator)
  (let loop ((start 0) (parts '()))
    (let ((index (string-contains text separator start)))
      (if index
          (loop (+ index (string-length separator)) (cons (substring text start index) parts))
          (reverse (cons (substring text start) parts))))))

(define (digits? text)
  (and (> (string-length text) 0) (string-every char-numeric? text)))

;; XDPH_WINDOW_SHARING_LIST: "<handle>[HC>]<class>[HT>]<title>[HE>]<address>[HA>]"
;; per window; the handle is what XDPH expects back.
(define (parse-window-list text)
  (filter-map
    (lambda (entry)
      (let* ((class-at (string-contains entry "[HC>]"))
             (title-at (and class-at (string-contains entry "[HT>]" class-at)))
             (end-at (and title-at (or (string-contains entry "[HE>]" title-at)
                                       (string-length entry)))))
        (and end-at
             (let ((handle (substring entry 0 class-at)))
               (and (digits? handle)
                    (list handle
                          (substring entry (+ class-at 5) title-at)
                          (substring entry (+ title-at 5) end-at)))))))
    (if (string? text) (split-on text "[HA>]") '())))

(define (screen-name? name)
  (and (> (string-length name) 0)
       (string-every (lambda (c) (or (char-alphabetic? c) (char-numeric? c)
                                     (memv c '(#\- #\_ #\.)))) name)))

(define (parse-screen-list text)
  (if (string? text) (filter screen-name? (split-on text "\n")) '()))

(define-record-type <share-ui>
  (%make-share-ui windows screens reply)
  share-ui?
  (windows share-ui-windows)
  (screens share-ui-screens)
  (reply share-reply set-reply!))

(define (make-share-ui windows screens)
  (%make-share-ui (take windows (min share-max-windows (length windows)))
                  (take screens (min share-max-screens (length screens)))
                  #f))

(define (share-closed? model) (and (share-reply model) #t))

(define (choose! model reply) (set-reply! model reply) #t)

(define (indexed key prefix)
  (and (string? key) (string-prefix? prefix key)
       (let ((index (string->number (substring key (string-length prefix)))))
         (and (exact-integer? index) (>= index 0) index))))

(define (share-activate! model key)
  (let ((screen (indexed key "share-screen-"))
        (window (indexed key "share-window-")))
    (cond
      ((share-reply model) #f)
      ((equal? key "share-region") (choose! model "region"))
      ((equal? key "share-cancel") (choose! model ""))
      ((and screen (< screen (length (share-ui-screens model))))
       (choose! model (string-append "screen:" (list-ref (share-ui-screens model) screen))))
      ((and window (< window (length (share-ui-windows model))))
       (choose! model (string-append "window:" (car (list-ref (share-ui-windows model) window)))))
      (else #f))))

(define (share-input! model message)
  (let ((event (field message "event")))
    (cond
      ((equal? event "activate") (share-activate! model (field message "key")))
      ((and (equal? event "keypress") (equal? (field message "name") "Escape"))
       (share-activate! model "share-cancel"))
      (else #f))))

(define (share-write-reply! model path)
  (when (and (share-reply model) (string? path) (> (string-length path) 0))
    (call-with-output-file path (lambda (port) (display (share-reply model) port)))))

(define (share-data model)
  `((sensitive . #t) (surface . "share")))

(define (clip text limit)
  (if (> (string-length text) limit)
      (string-append (substring text 0 (- limit 1)) "…")
      text))

(define (share-nodes model)
  (let ((nodes '()) (muted (theme-color 'text-muted)) (text-color (theme-color 'text)))
    (define (add node) (set! nodes (cons node nodes)))
    (define (label key x y w h text size color)
      (add `((key . ,key) (kind . "text") (order . 2) (bounds . ,(vector x y w h))
             (text . ,text) (font_size . ,size) (color . ,color))))
    (define (button key caption x y w style)
      (for-each add (scene-button-nodes key x y w 40 caption #t style
                                        #:text-size (assq-ref font-size 'larger))))
    (add `((key . "background") (kind . "rect") (bounds . #(0 0 720 760))
           (color . ,(theme-color 'background))))
    (add `((key . "share-focus") (kind . "rect") (bounds . #(0 0 1 1))
           (color . ,(theme-color 'background)) (input . #t) (autofocus . #t)))
    (label "share-title" 24 18 672 38 "Share your screen" (assq-ref font-size 'extra-large) text-color)
    (label "share-status" 24 62 672 26 "An application asked to capture the screen"
           (assq-ref font-size 'larger) muted)
    (label "share-screens-heading" 24 100 300 24 "Screens" (assq-ref font-size 'large) text-color)
    (for-each
      (lambda (name index)
        (button (format #f "share-screen-~a" index) (clip name 14)
                (+ 24 (* index 168)) 130 156 'primary-soft))
      (share-ui-screens model) (iota (length (share-ui-screens model))))
    (button "share-region" "Region…" 528 130 168 'surface)
    (label "share-windows-heading" 24 190 300 24 "Windows" (assq-ref font-size 'large) text-color)
    (if (null? (share-ui-windows model))
        (label "share-windows-empty" 24 222 672 24 "No windows can be shared"
               (assq-ref font-size 'normal) muted)
        (for-each
          (lambda (window index)
            (let ((y (+ 222 (* index 60))) (suffix (number->string index)))
              (add `((key . ,(string-append "share-card-" suffix)) (kind . "rect")
                     (bounds . ,(vector 24 y 672 52)) (color . ,(theme-color 'surface))))
              (label (string-append "share-class-" suffix) 40 (+ y 4) 480 22
                     (clip (cadr window) 48) (assq-ref font-size 'large) text-color)
              (label (string-append "share-name-" suffix) 40 (+ y 28) 480 20
                     (clip (caddr window) 64) (assq-ref font-size 'normal) muted)
              (button (string-append "share-window-" suffix) "Share" 560 (+ y 6) 120 'primary-soft)))
          (share-ui-windows model) (iota (length (share-ui-windows model)))))
    (button "share-cancel" "Cancel" 24 708 160 'surface)
    (label "share-footer" 200 718 496 20 "Esc cancels" (assq-ref font-size 'small) muted)
    (list->vector (reverse nodes))))
