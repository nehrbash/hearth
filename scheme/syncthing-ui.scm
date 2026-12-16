(define-module (syncthing-ui)
  #:use-module (ui)
  #:use-module (controls)
  #:use-module (theme)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-9)
  #:use-module (srfi srfi-13)
  #:export (make-syncthing-ui syncthing-ui-update! syncthing-ui-activate! syncthing-ui-input!
            syncthing-ui-nodes syncthing-ui-data syncthing-ui-status syncthing-ui-tab))

(define max-folders 24)
(define max-devices 24)
(define folder-rows 6)
(define device-rows 7)

(define (field value key) (and (list? value) (ui-field value key)))
(define (num value) (if (and (number? value) (real? value)) value 0))
(define (whole value) (inexact->exact (round value)))
(define (text-field value key) (let ((text (field value key))) (and (string? text) text)))

(define-record-type <syncthing-ui>
  (%make-syncthing-ui folders devices available error action-error busy summary updated status
                      tab pending)
  syncthing-ui?
  (folders folders set-folders!)
  (devices devices set-devices!)
  (available available? set-available!)
  (error error-text set-error-text!)
  (action-error action-error set-action-error!)
  (busy busy? set-busy!)
  (summary summary set-summary!)
  (updated updated set-updated!)
  (status syncthing-ui-status set-status!)
  (tab syncthing-ui-tab set-tab!)
  (pending pending? set-pending!))

(define (make-syncthing-ui)
  (%make-syncthing-ui '() '() #f #f #f #f "" 0 "Loading Syncthing…" "folders" #f))

(define (items value key)
  (let ((result (field value key)))
    (cond ((vector? result) (vector->list result))
          ((list? result) result)
          (else '()))))

(define (take-valid entries key limit)
  (let ((valid (filter (lambda (entry) (and (list? entry) (text-field entry key))) entries)))
    (if (> (length valid) limit) (take valid limit) valid)))

(define (syncthing-ui-update! model message)
  (let ((type (field message "type")))
    (cond
      ((equal? type "status")
       (set-folders! model (take-valid (items message "folders") "id" max-folders))
       (set-devices! model (take-valid (items message "devices") "id" max-devices))
       (set-available! model (eq? (field message "available") #t))
       (set-error-text! model (text-field message "error"))
       (set-action-error! model (text-field message "action_error"))
       (set-busy! model (eq? (field message "busy") #t))
       (set-summary! model (or (text-field message "summary") ""))
       (set-updated! model (num (field message "updated_ms")))
       (set-status! model (summary model))
       (unless (busy? model) (set-pending! model #f))
       #t)
      ((equal? type "unavailable")
       (set-pending! model #f)
       (set-available! model #f)
       (set-status! model "Syncthing service unavailable")
       #t)
      (else #f))))

(define (indexed key prefix)
  (and (string? key) (string-prefix? prefix key)
       (let ((index (string->number (substring key (string-length prefix)))))
         (and (exact-integer? index) (>= index 0) index))))

(define (blocked? model) (or (pending? model) (busy? model)))

(define (select-tab! model tab)
  (and (not (equal? (syncthing-ui-tab model) tab))
       (begin (set-tab! model tab) #t)))

(define (request! model send type entry)
  (send `((type . ,type) (id . ,(field entry "id"))))
  (set-pending! model #t)
  #t)

(define (syncthing-ui-activate! model key send)
  (let ((scan (indexed key "syncthing-scan-"))
        (pause-folder (indexed key "syncthing-pause-folder-"))
        (pause-device (indexed key "syncthing-pause-device-")))
    (define (entry list index) (and index (< index (length list)) (list-ref list index)))
    (cond
      ((equal? key "syncthing-tab-folders") (select-tab! model "folders"))
      ((equal? key "syncthing-tab-devices") (select-tab! model "devices"))
      ((blocked? model) #f)
      ((and scan (entry (folders model) scan))
       => (lambda (folder)
            (and (not (eq? (field folder "paused") #t))
                 (request! model send "scan_folder" folder))))
      ((and pause-folder (entry (folders model) pause-folder))
       => (lambda (folder) (request! model send "pause_folder" folder)))
      ((and pause-device (entry (devices model) pause-device))
       => (lambda (device) (request! model send "pause_device" device)))
      (else #f))))

(define (syncthing-ui-input! model message send)
  (let ((event (field message "event")) (name (field message "name")))
    (cond
      ((equal? event "activate") (syncthing-ui-activate! model (field message "key") send))
      ((and (equal? event "keypress") (equal? name "Left")) (select-tab! model "folders"))
      ((and (equal? event "keypress") (equal? name "Right")) (select-tab! model "devices"))
      (else #f))))

(define (syncthing-ui-data model) '((surface . "syncthing")))

(define (clip text limit)
  (if (> (string-length text) limit) (string-append (substring text 0 (- limit 1)) "…") text))

(define (join-parts parts) (string-join (filter string? parts) " · "))

(define (plural count word) (format #f "~a ~a~a" count word (if (= count 1) "" "s")))

(define (ago ms now)
  (and (> ms 0)
       (let ((seconds (max 0 (quotient (whole (- now ms)) 1000))))
         (cond ((< seconds 60) "just now")
               ((< seconds 3600) (format #f "~am ago" (quotient seconds 60)))
               ((< seconds 86400) (format #f "~ah ago" (quotient seconds 3600)))
               (else (format #f "~ad ago" (quotient seconds 86400)))))))

(define (connected-count model)
  (count (lambda (device) (eq? (field device "connected") #t)) (devices model)))

(define (header-status model)
  (cond ((not (available? model)) (syncthing-ui-status model))
        (else (format #f "~a · ~a of ~a devices connected" (summary model)
                      (connected-count model) (length (devices model))))))

(define (folder-detail folder)
  (let* ((state (or (text-field folder "state") "Unknown"))
         (paused? (eq? (field folder "paused") #t))
         (needed (whole (num (field folder "needed")))))
    (join-parts
      (list state
            (and (not paused?) (not (equal? state "Error"))
                 (format #f "~a%" (whole (* 100 (num (field folder "progress"))))))
            (and (> needed 0) (format #f "~a needed" (plural needed "item")))))))

(define (device-detail device now)
  (let ((completion (num (field device "completion")))
        (address (text-field device "address")))
    (join-parts
      (list (and (eq? (field device "paused") #t) "Paused")
            (if (eq? (field device "connected") #t)
                (if (and address (not (string-null? address)))
                    (string-append "Connected · " address)
                    "Connected")
                (let ((seen (ago (num (field device "last_seen_ms")) now)))
                  (if seen (string-append "Last seen " seen) "Never seen")))
            (and (>= completion 0) (format #f "~a%" (whole completion)))))))

(define (syncthing-ui-nodes model)
  (let ((nodes '()) (muted (theme-color 'text-muted)) (text-color (theme-color 'text))
        (blocked (blocked? model)))
    (define (add node) (set! nodes (cons node nodes)))
    (define (label key x y w h text size color)
      (add `((key . ,key) (kind . "text") (order . 2) (bounds . ,(vector x y w h))
             (text . ,text) (font_size . ,size) (color . ,color))))
    (define (card key y h)
      (add `((key . ,key) (kind . "rect") (bounds . ,(vector 24 y 672 h))
             (color . ,(theme-color 'surface)))))
    (define (more key y total shown)
      (when (> total shown)
        (label key 24 y 672 24 (format #f "and ~a more" (- total shown))
               (assq-ref font-size 'normal) muted)))
    (add `((key . "background") (kind . "rect") (bounds . #(0 0 720 760))
           (color . ,(theme-color 'background))))
    (add `((key . "syncthing-focus") (kind . "rect") (bounds . #(0 0 1 1))
           (color . ,(theme-color 'background)) (input . #t) (autofocus . #t)))
    (label "syncthing-title" 24 18 420 38 "Syncthing" (assq-ref font-size 'extra-large) text-color)
    (for-each add (scene-button-nodes "syncthing-tab-folders" 460 20 110 36 "Folders" #t
                                      (if (equal? (syncthing-ui-tab model) "folders") 'primary 'surface)
                                      #:text-size (assq-ref font-size 'larger)))
    (for-each add (scene-button-nodes "syncthing-tab-devices" 586 20 110 36 "Devices" #t
                                      (if (equal? (syncthing-ui-tab model) "devices") 'primary 'surface)
                                      #:text-size (assq-ref font-size 'larger)))
    (label "syncthing-status" 24 62 672 26 (header-status model) (assq-ref font-size 'larger) muted)
    (let ((problem (or (error-text model) (action-error model))))
      (when problem
        (label "syncthing-error" 24 92 672 26 (clip problem 90) (assq-ref font-size 'normal)
               (theme-color 'danger))))
    (if (equal? (syncthing-ui-tab model) "folders")
        (let ((total (length (folders model))))
          (for-each
            (lambda (index)
              (let* ((folder (list-ref (folders model) index)) (y (+ 132 (* index 96)))
                     (suffix (number->string index)) (paused? (eq? (field folder "paused") #t)))
                (card (string-append "syncthing-folder-card-" suffix) y 86)
                (label (string-append "syncthing-folder-name-" suffix) 40 (+ y 10) 440 28
                       (clip (or (text-field folder "name") (field folder "id")) 40)
                       (assq-ref font-size 'large) text-color)
                (label (string-append "syncthing-folder-state-" suffix) 40 (+ y 42) 440 20
                       (folder-detail folder) (assq-ref font-size 'normal) muted)
                (label (string-append "syncthing-folder-path-" suffix) 40 (+ y 64) 440 18
                       (clip (or (text-field folder "path") "") 64) (assq-ref font-size 'small) muted)
                (for-each add (scene-button-nodes (string-append "syncthing-scan-" suffix)
                                                  496 (+ y 25) 88 36 "Scan" (and (not blocked) (not paused?))
                                                  'surface-raised #:text-size (assq-ref font-size 'normal)))
                (for-each add (scene-button-nodes (string-append "syncthing-pause-folder-" suffix)
                                                  592 (+ y 25) 92 36 (if paused? "Resume" "Pause")
                                                  (not blocked) 'surface-raised
                                                  #:text-size (assq-ref font-size 'normal)))))
            (iota (min total folder-rows)))
          (more "syncthing-folders-more" 712 total folder-rows))
        (let ((total (length (devices model))))
          (for-each
            (lambda (index)
              (let* ((device (list-ref (devices model) index)) (y (+ 132 (* index 80)))
                     (suffix (number->string index)))
                (card (string-append "syncthing-device-card-" suffix) y 70)
                (label (string-append "syncthing-device-name-" suffix) 40 (+ y 8) 440 26
                       (clip (or (text-field device "name") (field device "id")) 40)
                       (assq-ref font-size 'large) text-color)
                (label (string-append "syncthing-device-state-" suffix) 40 (+ y 40) 440 20
                       (device-detail device (updated model)) (assq-ref font-size 'normal) muted)
                (for-each add (scene-button-nodes (string-append "syncthing-pause-device-" suffix)
                                                  592 (+ y 17) 92 36
                                                  (if (eq? (field device "paused") #t) "Resume" "Pause")
                                                  (not blocked) 'surface-raised
                                                  #:text-size (assq-ref font-size 'normal)))))
            (iota (min total device-rows)))
          (more "syncthing-devices-more" 696 total device-rows)))
    (list->vector (reverse nodes))))
