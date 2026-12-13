import { useCallback, useRef, type MouseEvent } from "react";

/**
 * 遮罩层防拖选误关钩子（I-272 ⑤）：
 * 只有在 mousedown 与 click 均直接落在遮罩层本身（e.target === e.currentTarget）时才关闭弹窗；
 * 从弹窗内输入框开始拖选文字、松手落到遮罩层上时绝不关闭。
 */
export function useBackdropClose(onClose: () => void, disabled = false) {
  const downOnBackdropRef = useRef(false);

  const onMouseDown = useCallback((event: MouseEvent<HTMLElement>) => {
    downOnBackdropRef.current = event.target === event.currentTarget;
  }, []);

  const onClick = useCallback(
    (event: MouseEvent<HTMLElement>) => {
      const startedOnBackdrop = downOnBackdropRef.current;
      downOnBackdropRef.current = false;
      if (disabled) return;
      if (startedOnBackdrop && event.target === event.currentTarget) {
        onClose();
      }
    },
    [disabled, onClose],
  );

  return { onMouseDown, onClick };
}
