(define-module (text-editor)
  #:use-module (ice-9 match)
  #:use-module (rnrs bytevectors)
  #:use-module (system foreign)
  #:use-module (srfi srfi-9)
  #:export (make-text-editor editor-text editor-cursor editor-anchor editor-selection
            editor-set-text! editor-input! editor-key! editor-place!))

(define-record-type <text-editor>
  (%make-text-editor text cursor anchor breaks)
  text-editor?
  (text editor-text set-text!)
  (cursor editor-cursor set-cursor!)
  (anchor editor-anchor set-anchor!)
  (breaks editor-breaks set-breaks!))

(define grapheme-breaks
  (pointer->procedure void (dynamic-func "u32_grapheme_breaks" (dynamic-link "libunistring"))
                      (list '* size_t '*)))

(define (text-breaks text)
  (let* ((count (string-length text)) (breaks (make-bytevector (+ count 1) 1)))
    (unless (zero? count)
      (let ((codepoints (string->utf32 text (native-endianness))))
        (grapheme-breaks (bytevector->pointer codepoints) count (bytevector->pointer breaks))))
    breaks))

(define (boundary editor target direction)
  (let ((end (string-length (editor-text editor))))
    (let loop ((index (max 0 (min target end))))
      (if (= 1 (bytevector-u8-ref (editor-breaks editor) index)) index
          (loop (+ index direction))))))

(define (make-text-editor . rest)
  (let ((text (if (pair? rest) (car rest) "")))
    (%make-text-editor text (string-length text) #f (text-breaks text))))

(define (editor-selection editor)
  (and (editor-anchor editor)
       (cons (min (editor-anchor editor) (editor-cursor editor))
             (max (editor-anchor editor) (editor-cursor editor)))))

(define (editor-set-text! editor text)
  (set-text! editor text)
  (set-breaks! editor (text-breaks text))
  (set-cursor! editor (string-length text))
  (set-anchor! editor #f)
  text)

(define (replace-range! editor start end replacement)
  (let* ((text (editor-text editor))
         (next (string-append (substring text 0 start) replacement (substring text end)))
         (cursor (+ start (string-length replacement))))
    (set-text! editor next)
    (set-breaks! editor (text-breaks next))
    (set-cursor! editor (boundary editor cursor 1))
    (set-anchor! editor #f)
    next))

(define (editor-input! editor value limit)
  (let* ((selection (editor-selection editor))
         (start (if selection (car selection) (editor-cursor editor)))
         (end (if selection (cdr selection) (editor-cursor editor)))
         (next-length (+ (- (string-length (editor-text editor)) (- end start)) (string-length value))))
    (and (<= next-length limit) (replace-range! editor start end value))))

(define (word-char? ch)
  (or (char-alphabetic? ch) (char-numeric? ch) (char=? ch #\_)))

(define (word-left text cursor)
  (let skip-separator ((i cursor))
    (if (and (> i 0) (not (word-char? (string-ref text (- i 1))))
             (not (char=? (string-ref text (- i 1)) #\newline)))
        (skip-separator (- i 1))
        (let skip-word ((i i))
          (if (and (> i 0) (word-char? (string-ref text (- i 1))))
              (skip-word (- i 1)) i)))))

(define (word-right text cursor)
  (let ((n (string-length text)))
    (let skip-word ((i cursor))
      (if (and (< i n) (word-char? (string-ref text i)))
          (skip-word (+ i 1))
          (let skip-separator ((i i))
            (if (and (< i n) (not (word-char? (string-ref text i)))
                     (not (char=? (string-ref text i) #\newline)))
                (skip-separator (+ i 1)) i))))))

(define (line-start text cursor)
  (let loop ((i cursor))
    (if (or (zero? i) (char=? (string-ref text (- i 1)) #\newline)) i
        (loop (- i 1)))))

(define (line-end text cursor)
  (let ((n (string-length text)))
    (let loop ((i cursor))
      (if (or (= i n) (char=? (string-ref text i) #\newline)) i
          (loop (+ i 1))))))

(define (modifiers message)
  (let ((value (field message "modifiers")))
    (cond ((vector? value) (vector->list value)) ((list? value) value) (else '()))))

(define (field value key)
  (or (assoc-ref value key) (assq-ref value (string->symbol key))))

(define (modified? message name)
  (let loop ((values (modifiers message)))
    (and (pair? values)
         (or (and (string? (car values)) (string-ci=? name (car values)))
             (loop (cdr values))))))

(define (move! editor target shift?)
  (let ((old (editor-cursor editor)))
    (unless (and shift? (editor-anchor editor))
      (set-anchor! editor (and shift? old)))
    (set-cursor! editor (boundary editor target -1))
    #t))

(define (editor-place! editor target extend?)
  (let ((target (max 0 (min (string-length (editor-text editor)) target))))
    (if extend?
        (unless (editor-anchor editor) (set-anchor! editor (editor-cursor editor)))
        (set-anchor! editor #f))
    (set-cursor! editor (boundary editor target -1))
    #t))

(define (delete! editor backwards? by-word?)
  (let* ((selection (editor-selection editor))
         (text (editor-text editor))
         (cursor (editor-cursor editor))
         (start (cond (selection (car selection))
                      (backwards? (if by-word? (word-left text cursor) (max 0 (- cursor 1))))
                      (else cursor)))
         (end (cond (selection (cdr selection))
                    (backwards? cursor)
                    (by-word? (word-right text cursor))
                    (else (min (string-length text) (+ cursor 1))))))
    (if (= start end) #t
        (begin (replace-range! editor (boundary editor start -1) (boundary editor end 1) "") #t))))

(define (editor-key! editor message)
  (and (equal? (field message "event") "keypress")
       (let* ((name (field message "name"))
              (shift? (modified? message "Shift"))
              (control? (or (modified? message "Control") (modified? message "Ctrl")))
              (text (editor-text editor))
              (cursor (editor-cursor editor)))
         (match name
           ("Left" (move! editor (if control? (word-left text cursor) (max 0 (- cursor 1))) shift?))
           ("Right" (move! editor (boundary editor (if control? (word-right text cursor) (+ cursor 1)) 1) shift?))
           ("Home" (move! editor (if control? 0 (line-start text cursor)) shift?))
           ("End" (move! editor (if control? (string-length text) (line-end text cursor)) shift?))
           ("BackSpace" (delete! editor #t control?))
           ("Delete" (delete! editor #f control?))
           ("Cut" (and (editor-selection editor) (delete! editor #f #f)))
           ((or "a" "A") (if control?
                               (begin (set-anchor! editor 0) (set-cursor! editor (string-length text)) #t)
                               #f))
           (_ #f)))))
