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

(define (share-nodes model)
  (let* ((muted (theme-color 'text-muted))
         (size (lambda (name) (assq-ref font-size name)))
         (windows (share-ui-windows model))
         (card
           (lambda (window index)
             (let ((suffix (number->string index)))
               (layout-row (string-append "share-card-" suffix)
                           '((align . "center") (gap . 12) (padding . #(4 12 4 12)))
                 (layout-fill (string-append "share-card-" suffix "-bg") (theme-color 'surface-raised))
                 (layout-column (string-append "share-info-" suffix) '((grow . 1))
                   (layout-text (string-append "share-class-" suffix) (cadr window)
                                #:size (size 'large))
                   (layout-text (string-append "share-name-" suffix) (caddr window)
                                #:color muted))
                 (layout-button (string-append "share-window-" suffix) "Share" #t 'primary-soft
                                #:text-size (size 'larger)))))))
    (list->vector
      (cons
          `((key . "share-focus") (parent . "share-panel") (kind . "rect")
            (bounds . #(0 0 1 1)) (color . ,(theme-color 'surface)) (input . #t)
            (autofocus . #t))
          (layout-column "share-panel" '((width . 640) (padding . 20) (gap . 8))
            (layout-text "share-title" "Share your screen" #:size (size 'extra-large))
            (layout-text "share-status" "An application asked to capture the screen"
                         #:size (size 'larger) #:color muted)
            (layout-text "share-screens-heading" "Screens" #:size (size 'large))
            (layout-row "share-screens" '((gap . 12) (align . "center"))
              (apply layout-row "share-screen-buttons" '((gap . 12))
                     (map (lambda (name index)
                            (layout-button (format #f "share-screen-~a" index) name #t 'primary-soft
                                           #:text-size (size 'larger)))
                          (share-ui-screens model) (iota (length (share-ui-screens model)))))
              (layout-button "share-region" "Region…" #t 'surface-raised
                             #:text-size (size 'larger)))
            (layout-text "share-windows-heading" "Windows" #:size (size 'large))
            (if (null? windows)
                (layout-text "share-windows-empty" "No windows can be shared" #:color muted)
                (apply layout-column "share-windows" '((gap . 6))
                       (map card windows (iota (length windows)))))
            (layout-row "share-footer-row" '((align . "center") (gap . 16))
              (layout-button "share-cancel" "Cancel" #t 'surface-raised
                             #:text-size (size 'larger))
              (layout-text "share-footer" "Esc cancels" #:size (size 'small) #:color muted)))))))
